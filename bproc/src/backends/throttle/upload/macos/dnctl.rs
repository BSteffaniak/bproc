// macOS upload throttling backend: a thin wrapper over the shared PF +
// dummynet controller (see `throttle::macos_pf`).

use crate::backends::throttle::UploadThrottleBackend;
use crate::backends::throttle::macos_pf::{self, Direction};
use crate::backends::{BackendCapabilities, BackendPriority};
use crate::process::TrafficType;
use anyhow::Result;
use std::collections::HashMap;

/// macOS upload (egress) throttling via PF and dummynet
pub struct DnctlUpload;

impl DnctlUpload {
    pub fn new() -> Result<Self> {
        Ok(Self)
    }
}

impl UploadThrottleBackend for DnctlUpload {
    fn name(&self) -> &'static str {
        "dnctl"
    }

    fn priority(&self) -> BackendPriority {
        BackendPriority::Best
    }

    fn is_available() -> bool {
        macos_pf::tools_installed()
    }

    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            ipv4_support: true,
            ipv6_support: true,
            per_process: true,
            per_connection: false,
        }
    }

    fn init(&mut self) -> Result<()> {
        Ok(())
    }

    fn throttle_upload(
        &mut self,
        pid: i32,
        process_name: String,
        limit_bytes_per_sec: u64,
        traffic_type: TrafficType,
    ) -> Result<()> {
        macos_pf::controller().set_limit(
            pid,
            process_name,
            Direction::Upload,
            limit_bytes_per_sec,
            traffic_type,
        )?;
        macos_pf::ensure_monitor();
        Ok(())
    }

    fn remove_upload_throttle(&mut self, pid: i32) -> Result<()> {
        macos_pf::controller().remove(pid, Direction::Upload)
    }

    fn get_upload_throttle(&self, pid: i32) -> Option<u64> {
        macos_pf::controller().limit(pid, Direction::Upload)
    }

    fn get_all_throttles(&self) -> HashMap<i32, u64> {
        macos_pf::controller().limits(Direction::Upload)
    }

    fn cleanup(&mut self) -> Result<()> {
        macos_pf::controller().remove_all(Direction::Upload)
    }

    fn supports_traffic_type(&self, _traffic_type: TrafficType) -> bool {
        true
    }
}
