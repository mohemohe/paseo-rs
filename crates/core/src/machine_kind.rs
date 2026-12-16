//! Best-effort host classification for server_info.
use std::sync::OnceLock;

/// Cache the first probe, including an unknown result.
pub fn host_machine_kind() -> Option<&'static str> {
    static KIND: OnceLock<Option<&'static str>> = OnceLock::new();
    *KIND.get_or_init(detect_host_machine_kind)
}

/// Blocking probe. Returns None for unknown hardware or unsupported platforms.
pub fn detect_host_machine_kind() -> Option<&'static str> {
    match std::env::consts::OS {
        "macos" => mac_probe("/usr/sbin/ioreg", &["-rd1", "-c", "IOPlatformExpertDevice"])
            .as_deref()
            .and_then(ioreg_model)
            .and_then(mac_kind)
            .or_else(|| {
                mac_probe("/usr/sbin/sysctl", &["-n", "hw.model"])
                    .as_deref()
                    .and_then(mac_kind)
            }),
        "linux" => {
            let read = |path: &str| {
                std::fs::read_to_string(path)
                    .unwrap_or_default()
                    .replace('\0', "")
                    .trim()
                    .to_owned()
            };
            let dmi = |field: &str| read(&format!("/sys/class/dmi/id/{field}"));
            linux_kind(
                ["/.dockerenv", "/run/.containerenv"]
                    .iter()
                    .any(|p| std::path::Path::new(p).exists()),
                &read("/proc/version"),
                &read("/proc/device-tree/model"),
                &["sys_vendor", "product_name", "bios_vendor", "board_vendor"]
                    .map(dmi)
                    .join(" "),
                &dmi("chassis_type"),
            )
        }
        _ => None,
    }
}

fn mac_probe(program: &str, args: &[&str]) -> Option<String> {
    use std::{
        io::Read,
        process::{Command, Stdio},
        thread,
        time::{Duration, Instant},
    };
    let mut child = Command::new(program)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let start = Instant::now();
    // Drain concurrently so a full pipe cannot stall ioreg.
    let mut stdout = child.stdout.take()?;
    let reader = thread::spawn(move || {
        let mut text = String::new();
        stdout.read_to_string(&mut text).ok()?;
        Some(text)
    });
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return reader.join().ok()?,
            Ok(Some(_)) => return None,
            Ok(None) if start.elapsed() < Duration::from_millis(1500) => {
                thread::sleep(Duration::from_millis(10))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

fn ioreg_model(output: &str) -> Option<&str> {
    ["\"product-name\"", "\"model\""]
        .into_iter()
        .find_map(|key| {
            output.lines().find_map(|line| {
                let (name, value) = line.split_once('=')?;
                if !name.trim().eq_ignore_ascii_case(key) {
                    return None;
                }
                let model = value
                    .trim()
                    .strip_prefix("<\"")?
                    .strip_suffix("\">")?
                    .trim();
                (!model.is_empty()).then_some(model)
            })
        })
}

fn mac_kind(model: &str) -> Option<&'static str> {
    let model = model.to_ascii_lowercase();
    [
        ("macbook", "laptop"),
        ("macmini", "mini"),
        ("mac mini", "mini"),
        ("imac", "desktop"),
        ("macstudio", "workstation"),
        ("mac studio", "workstation"),
        ("macpro", "workstation"),
        ("mac pro", "workstation"),
    ]
    .into_iter()
    .find_map(|(marker, kind)| model.contains(marker).then_some(kind))
}

fn linux_kind(
    container: bool,
    version: &str,
    model: &str,
    dmi: &str,
    chassis: &str,
) -> Option<&'static str> {
    fn contains_any(text: &str, markers: &[&str]) -> bool {
        let text = text.to_ascii_lowercase();
        markers.iter().any(|m| text.contains(m))
    }
    if container {
        return Some("container");
    }
    if contains_any(version, &["microsoft", "wsl"]) {
        return Some("desktop");
    }
    if contains_any(
        model,
        &[
            "raspberry pi",
            "orange pi",
            "banana pi",
            "rock pi",
            "jetson",
            "beaglebone",
            "odroid",
            "pine64",
            "radxa",
        ],
    ) {
        return Some("board");
    }
    if contains_any(
        dmi,
        &[
            "amazon",
            "aws",
            "ec2",
            "google",
            "gce",
            "digitalocean",
            "hetzner",
            "linode",
            "akamai",
            "vultr",
            "ovh",
            "scaleway",
            "oracle",
            "qemu",
            "kvm",
            "vmware",
            "virtualbox",
            "xen",
            "bochs",
            "parallels",
            "proxmox",
            "hyper-v",
            "virtual machine",
            "openstack",
            "upcloud",
            "fly.io",
        ],
    ) {
        return Some("cloud");
    }
    chassis_kind(chassis)
}

fn chassis_kind(value: &str) -> Option<&'static str> {
    match value.trim().parse::<u8>().ok()? {
        8..=11 | 14 | 30..=32 => Some("laptop"),
        35 => Some("mini"),
        3..=7 | 13 | 15 | 16 => Some("desktop"),
        17 | 23 | 25 | 28 | 29 => Some("server"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mac_models() {
        for (model, kind) in [
            ("MacBookPro18,3", "laptop"),
            ("MacBookAir10,1", "laptop"),
            ("Macmini9,1", "mini"),
            ("Mac mini", "mini"),
            ("iMac21,1", "desktop"),
            ("MacStudio1,1", "workstation"),
            ("MacPro7,1", "workstation"),
        ] {
            assert_eq!(mac_kind(model), Some(kind));
        }
        assert_eq!(mac_kind("Mac15,6"), None);
        assert_eq!(mac_kind(""), None);
        let output = r#"
            "model" = <"Mac15,6">
            "product-name" = <"MacBook Pro">
        "#;
        assert_eq!(ioreg_model(output).and_then(mac_kind), Some("laptop"));
        assert_eq!(ioreg_model(r#""model"=<"Macmini9,1">"#), Some("Macmini9,1"));
    }

    #[test]
    fn linux_priority() {
        assert_eq!(linux_kind(true, "", "", "Hetzner", "17"), Some("container"));
        assert_eq!(
            linux_kind(
                false,
                "Linux version 5.15.153.1-microsoft-standard-WSL2",
                "",
                "QEMU",
                "17"
            ),
            Some("desktop")
        );
        assert_eq!(
            linux_kind(false, "", "Raspberry Pi 5 Model B Rev 1.0", "QEMU", "17"),
            Some("board")
        );
        for vendor in ["Hetzner vServer", "Amazon EC2", "QEMU"] {
            assert_eq!(linux_kind(false, "", "", vendor, "17"), Some("cloud"));
        }
        for (vendor, id, kind) in [
            ("LENOVO", "10", "laptop"),
            ("ASUS", "35", "mini"),
            ("Dell Inc.", "3", "desktop"),
            ("Supermicro", "23", "server"),
        ] {
            assert_eq!(linux_kind(false, "", "", vendor, id), Some(kind));
        }
        assert_eq!(linux_kind(false, "", "", "", ""), None);
        assert_eq!(chassis_kind("99"), None);
    }
}
