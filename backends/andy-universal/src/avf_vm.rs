//! Android 16/17 AVF (`VirtualizationService` / `crosvm`) & ARM64 `/dev/kvm` VM builder.
//!
//! Produces canonical Android Virtualization Framework `vm_config.json` files for pKVM phones
//! (Pixel 8–10+, Snapdragon 8 Gen 3 / 8 Elite, Dimensity 9400+) and matching `qemu-system-aarch64`
//! `/dev/kvm` + `vhost-vsock-pci` command lines for desktop ARM64 verification.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AvfDiskSpec {
    pub image: String,
    pub writable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AvfSharedPathSpec {
    pub path: String,
    pub tag: String,
    pub uid: u32,
    pub gid: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AvfGpuSpec {
    pub backend: String,
    pub context_types: Vec<String>,
}

/// Canonical Android 16/17 VirtualizationService (`apex/com.android.virt/bin/vm`) config schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AvfVmConfig {
    pub name: String,
    pub kernel: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub initrd: Option<String>,
    pub params: String,
    pub protected: bool,
    pub memory_mib: u32,
    pub cpu_topology: String,
    pub guest_cid: u32,
    pub vsock_bridge_port: u32,
    pub balloon: bool,
    pub network: bool,
    pub gpu: AvfGpuSpec,
    pub disks: Vec<AvfDiskSpec>,
    pub shared_paths: Vec<AvfSharedPathSpec>,
}

impl Default for AvfVmConfig {
    fn default() -> Self {
        Self {
            name: "andy-linux-avf".into(),
            kernel: "/data/andy/avf/Image".into(),
            initrd: Some("/data/andy/avf/initramfs.cpio.gz".into()),
            params: "console=hvc0 root=/dev/vda rw quiet init=/usr/local/bin/andy-avf-init andy.vsock_port=7300".into(),
            protected: false,
            memory_mib: 4096,
            cpu_topology: "match_host".into(),
            guest_cid: 42,
            vsock_bridge_port: 7300,
            balloon: true,
            network: true,
            gpu: AvfGpuSpec {
                backend: "virglrenderer".into(),
                context_types: vec!["venus".into(), "cross-domain".into()],
            },
            disks: vec![AvfDiskSpec {
                image: "/data/andy/avf/arch-rootfs.img".into(),
                writable: true,
            }],
            shared_paths: vec![AvfSharedPathSpec {
                path: "/data/media/0".into(),
                tag: "andy_phone".into(),
                uid: 10500,
                gid: 10500,
            }],
        }
    }
}

impl AvfVmConfig {
    pub fn to_pretty_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("valid AvfVmConfig JSON")
    }

    /// Builds the exact Android `apex/com.android.virt/bin/vm` invocation argv.
    pub fn android_vm_argv(&self, config_json_path: &PathBuf) -> Vec<String> {
        vec![
            "/apex/com.android.virt/bin/vm".into(),
            "run".into(),
            config_json_path.display().to_string(),
        ]
    }

    /// Builds a hardware-accelerated ARM64 `/dev/kvm` + `vhost-vsock-pci` QEMU argv
    /// used on an ARM64 Linux host to verify the guest `AF_VSOCK` runtime against a real hypervisor.
    pub fn qemu_kvm_argv(&self, vcpus: u32) -> Vec<String> {
        let mut argv = vec![
            "qemu-system-aarch64".into(),
            "-machine".into(),
            "virt,accel=kvm,gic-version=3".into(),
            "-cpu".into(),
            "host".into(),
            "-smp".into(),
            vcpus.max(1).to_string(),
            "-m".into(),
            self.memory_mib.to_string(),
            "-kernel".into(),
            self.kernel.clone(),
        ];
        if let Some(initrd) = &self.initrd {
            argv.push("-initrd".into());
            argv.push(initrd.clone());
        }
        argv.push("-append".into());
        argv.push(self.params.clone());
        argv.push("-device".into());
        argv.push(format!("vhost-vsock-pci,guest-cid={}", self.guest_cid));
        for (idx, disk) in self.disks.iter().enumerate() {
            let ro = if disk.writable { "off" } else { "on" };
            argv.push("-drive".into());
            argv.push(format!(
                "if=none,id=d{idx},file={},format=raw,readonly={ro}",
                disk.image
            ));
            argv.push("-device".into());
            argv.push(format!("virtio-blk-pci,drive=d{idx}"));
        }
        argv.push("-nographic".into());
        argv.push("-no-reboot".into());
        argv
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avf_config_includes_venus_gpu_vsock_and_phone_virtio_fs() {
        let cfg = AvfVmConfig::default();
        let js = cfg.to_pretty_json();
        assert!(js.contains("\"venus\""));
        assert!(js.contains("\"cross-domain\""));
        assert!(js.contains("\"andy_phone\""));
        assert!(js.contains("\"vsock_bridge_port\": 7300"));
        let qemu = cfg.qemu_kvm_argv(4);
        assert!(qemu.iter().any(|a| a == "vhost-vsock-pci,guest-cid=42"));
    }
}
