/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Data and main loop of WebGPU thread.

use std::ops::ControlFlow;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use log::{info, warn};
use paint_api::{CrossProcessPaintApi, WebRenderExternalImageIdManager};
use rustc_hash::FxHashMap;
use servo_base::generic_channel::{
    GenericReceiver, GenericReceiverSet, GenericSelectionResult, GenericSender,
};
use servo_config::pref;
use webgpu_traits::{WebGPUMsg, WebGPURequest};
use wgpu_core::instance::Instance;
use wgpu_core_remote::global::Global;
use wgpu_types::InstanceDescriptor;

use crate::canvas_context::WebGpuExternalImageMap;
use crate::poll_thread::Poller;
use crate::wgpu_global::WGPUGlobal;

#[expect(clippy::upper_case_acronyms)] // Name of the library
pub(crate) struct WGPU {
    receivers: GenericReceiverSet<WebGPURequest>,
    globals: FxHashMap<u64, WGPUGlobal>,
    instance: Arc<wgpu_core::instance::Instance>,
    pub(crate) paint_api: CrossProcessPaintApi,
    pub(crate) webrender_external_image_id_manager: WebRenderExternalImageIdManager,
    pub(crate) wgpu_image_map: WebGpuExternalImageMap,
    /// Provides access to poller thread
    pub(crate) poller: Rc<Poller>,
}

impl WGPU {
    pub(crate) fn new(
        paint_api: CrossProcessPaintApi,
        webrender_external_image_id_manager: WebRenderExternalImageIdManager,
        wgpu_image_map: WebGpuExternalImageMap,
    ) -> Self {
        let backend_pref = pref!(dom_webgpu_wgpu_backend);
        let backends = if backend_pref.is_empty() {
            wgpu_types::Backends::PRIMARY
        } else {
            info!(
                "Selecting backends based on dom.webgpu.wgpu_backend pref: {:?}",
                backend_pref
            );
            wgpu_types::Backends::from_comma_list(&backend_pref)
        };
        let instance = Instance::new(
            "wgpu-core",
            InstanceDescriptor {
                backends,
                backend_options: wgpu_types::BackendOptions {
                    gl: wgpu_types::GlBackendOptions {
                        gles_minor_version: wgpu_types::Gles3MinorVersion::Automatic,
                        fence_behavior: wgpu_types::GlFenceBehavior::Normal,
                        debug_fns: wgpu_types::GlDebugFns::Auto,
                    },
                    dx12: wgpu_types::Dx12BackendOptions::default(),
                    vulkan: wgpu_types::VulkanBackendOptions::default(),
                    noop: wgpu_types::NoopBackendOptions::default(),
                },

                flags: wgpu_types::InstanceFlags::from_build_config() |
                    wgpu_types::InstanceFlags::AUTOMATIC_TIMESTAMP_NORMALIZATION |
                    wgpu_types::InstanceFlags::STRICT_WEBGPU_COMPLIANCE,
                memory_budget_thresholds: wgpu_types::MemoryBudgetThresholds {
                    for_resource_creation: Some(95),
                    for_device_loss: Some(99),
                },
                display: None,
            },
            None,
        );
        WGPU {
            poller: Rc::new(Poller::new(instance.clone())),
            receivers: GenericReceiverSet::new(),
            instance: instance.clone(),
            globals: FxHashMap::default(),
            paint_api,
            webrender_external_image_id_manager,
            wgpu_image_map,
        }
    }

    pub(crate) fn create_wgpu_global(
        &mut self,
        receiver: GenericReceiver<WebGPURequest>,
        sender: GenericSender<WebGPURequest>,
        script_sender: GenericSender<WebGPUMsg>,
    ) {
        let id = self.receivers.add(receiver);
        self.globals.insert(
            id,
            WGPUGlobal {
                sender,
                script_sender,
                global: Global::from_instance(Arc::clone(&self.instance)),
                devices: FxHashMap::default(),
                buffers: Arc::new(Mutex::new(FxHashMap::default())),
                paint_api: self.paint_api.clone(),
                webrender_external_image_id_manager: self
                    .webrender_external_image_id_manager
                    .clone(),
                wgpu_image_map: self.wgpu_image_map.clone(),
                poller: self.poller.clone(),
            },
        );
    }

    pub(crate) fn run(&mut self) {
        let mut selector = self.receivers.selector();
        loop {
            for msg in selector.select() {
                match msg {
                    GenericSelectionResult::MessageReceived(i, msg) => {
                        log::trace!("recv: {msg:?}");
                        match self
                            .globals
                            .get_mut(&i)
                            .expect("WGPU global should exist for a live channel")
                            .handle_msg(msg)
                        {
                            ControlFlow::Continue(()) => {},
                            ControlFlow::Break(()) => {},
                        }
                    },
                    GenericSelectionResult::ChannelClosed(i) => {
                        let global = self
                            .globals
                            .remove(&i)
                            .expect("WGPU global should exists for a live channel");
                        if let Err(e) = global.script_sender.send(WebGPUMsg::Exit) {
                            warn!("Failed to send WebGPUMsg::Exit to script ({})", e);
                        }
                    },
                    GenericSelectionResult::AllChannelsClosed(_) => break,
                    GenericSelectionResult::Error(error) => {
                        log::error!("Error on receiving message in WGPU thread: {error}")
                    },
                }
            }
        }
    }
}
