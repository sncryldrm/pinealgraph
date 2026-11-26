//! Host hardware and toolchain inventory collected without panicking.

use serde::{Deserialize, Serialize};
use std::process::Command;

/// Snapshot of host CPU, RAM, OS/architecture, and Rust compiler version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HardwareInfo {
    /// Operating system name (e.g., `"macos"`, `"linux"`).
    pub os: String,
    /// CPU architecture (e.g., `"aarch64"`, `"x86_64"`).
    pub arch: String,
    /// Human-readable CPU model string if detectable.
    pub cpu_model: String,
    /// Number of logical CPU cores available to the process.
    pub logical_cores: usize,
    /// Total physical RAM in bytes if detectable.
    pub total_ram_bytes: Option<u64>,
    /// Output of `rustc --version` if detectable.
    pub rustc_version: String,
}

impl HardwareInfo {
    /// Collects host hardware metadata cleanly, falling back to `"unknown"` on missing probes.
    pub fn detect() -> Self {
        let os = std::env::consts::OS.to_owned();
        let arch = std::env::consts::ARCH.to_owned();
        let logical_cores = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1);
        let cpu_model = detect_cpu_model();
        let total_ram_bytes = detect_total_ram_bytes();
        let rustc_version = detect_rustc_version();

        Self {
            os,
            arch,
            cpu_model,
            logical_cores,
            total_ram_bytes,
            rustc_version,
        }
    }

    /// Formats total RAM in GiB (e.g., `"16.0 GiB"`), or `"unknown"` when unavailable.
    pub fn total_ram_human(&self) -> String {
        match self.total_ram_bytes {
            Some(bytes) if bytes > 0 => {
                let gib = (bytes as f64) / (1024.0 * 1024.0 * 1024.0);
                format!("{gib:.1} GiB")
            }
            _ => "unknown".to_owned(),
        }
    }

    /// Formats a compact one-line summary for Markdown reports and CLI output.
    pub fn summary_line(&self) -> String {
        format!(
            "{} ({} logical cores) | RAM: {} | OS: {}/{} | {}",
            self.cpu_model,
            self.logical_cores,
            self.total_ram_human(),
            self.os,
            self.arch,
            self.rustc_version
        )
    }
}

fn run_command_stdout(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program).args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn detect_cpu_model() -> String {
    if cfg!(target_os = "macos") {
        if let Some(brand) = run_command_stdout("sysctl", &["-n", "machdep.cpu.brand_string"]) {
            return brand;
        }
        if let Some(model) = run_command_stdout("sysctl", &["-n", "hw.model"]) {
            return model;
        }
    } else if cfg!(target_os = "linux") {
        if let Ok(cpuinfo) = std::fs::read_to_string("/proc/cpuinfo") {
            for prefix in ["model name", "Model", "Hardware"] {
                for line in cpuinfo.lines() {
                    if let Some((key, val)) = line.split_once(':') {
                        if key.trim().eq_ignore_ascii_case(prefix) {
                            let val = val.trim();
                            if !val.is_empty() {
                                return val.to_owned();
                            }
                        }
                    }
                }
            }
        }
    }
    "unknown".to_owned()
}

fn detect_total_ram_bytes() -> Option<u64> {
    if cfg!(target_os = "macos") {
        let raw = run_command_stdout("sysctl", &["-n", "hw.memsize"])?;
        raw.parse::<u64>().ok()
    } else if cfg!(target_os = "linux") {
        let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
        for line in meminfo.lines() {
            if let Some(rest) = line.strip_prefix("MemTotal:") {
                let kb = rest.split_whitespace().next()?.parse::<u64>().ok()?;
                return kb.checked_mul(1024);
            }
        }
        None
    } else {
        None
    }
}

fn detect_rustc_version() -> String {
    run_command_stdout("rustc", &["--version"]).unwrap_or_else(|| "rustc unknown".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_hardware_never_panics_and_populates_fields() {
        let info = HardwareInfo::detect();
        assert!(!info.os.is_empty());
        assert!(!info.arch.is_empty());
        assert!(info.logical_cores >= 1);
        assert!(!info.cpu_model.is_empty());
        assert!(!info.rustc_version.is_empty());
        assert!(info.summary_line().contains(&info.os));
    }

    #[test]
    fn human_ram_formatting_handles_some_and_none() {
        let info = HardwareInfo {
            os: "macos".to_owned(),
            arch: "aarch64".to_owned(),
            cpu_model: "Apple M3".to_owned(),
            logical_cores: 8,
            total_ram_bytes: Some(16 * 1024 * 1024 * 1024),
            rustc_version: "rustc 1.82.0".to_owned(),
        };
        assert_eq!(info.total_ram_human(), "16.0 GiB");

        let unknown = HardwareInfo {
            total_ram_bytes: None,
            ..info
        };
        assert_eq!(unknown.total_ram_human(), "unknown");
    }
}
