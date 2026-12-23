//! MiniFuse 1 sample rate discovery and switching on Linux (ALSA + PipeWire).

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use serde::Deserialize;

use super::{SampleRate, protocol};

const STANDARD_RATES: [u32; 6] = [44_100, 48_000, 88_200, 96_000, 176_400, 192_000];

/// Reads the MiniFuse 1 sample rate from ALSA (`/proc/asound`) and PipeWire.
pub fn sample_rate(serial: &str) -> Option<SampleRate> {
    let (mut current, mut available) = find_alsa_rates(serial);
    if current.is_none() {
        current = query_pw_metadata_rate().or_else(query_pactl_minifuse_rate);
    }
    if available.is_empty() {
        current?;
        available = STANDARD_RATES.to_vec();
    }
    Some(SampleRate {
        current,
        available,
        settable: has_pw_metadata(),
    })
}

/// Switches PipeWire's clock rate via `pw-metadata`.
pub fn set_sample_rate(rate: u32) -> Result<(), String> {
    set_pw_metadata("clock.force-rate", rate)
}

pub(crate) const QUANTUM_SIZES: [u32; 7] = [32, 64, 128, 256, 512, 1024, 2048];

pub(crate) fn pipewire_quantum() -> Option<(u32, u32)> {
    let text = query_pw_metadata()?;
    Some((
        metadata_number(&text, "clock.quantum")?,
        metadata_number(&text, "clock.force-quantum")?,
    ))
}

pub(crate) fn set_pipewire_quantum(frames: u32) -> Result<(), String> {
    set_pw_metadata("clock.force-quantum", frames)?;
    if pipewire_quantum().is_none_or(|(_, forced)| forced != frames) {
        return Err(crate::tr!("PipeWire did not confirm the new quantum."));
    }
    Ok(())
}

fn set_pw_metadata(key: &str, value: u32) -> Result<(), String> {
    let output = Command::new("pw-metadata")
        .args(["-n", "settings", "0", key, &value.to_string()])
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("pw-metadata: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            format!("pw-metadata exited with {}", output.status)
        } else {
            stderr
        });
    }
    Ok(())
}

fn has_pw_metadata() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| command_in_path("pw-metadata"))
}

fn command_in_path(name: &str) -> bool {
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&paths).any(|dir| {
        let candidate = dir.join(name);
        fs::metadata(&candidate)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    })
}

fn find_alsa_rates(serial: &str) -> (Option<u32>, Vec<u32>) {
    let Ok(entries) = fs::read_dir(Path::new("/proc/asound")) else {
        return (None, Vec::new());
    };
    let target_usbid = format!("{:04x}:{:04x}", protocol::VENDOR_ID, protocol::PRODUCT_ID);
    let mut best: Option<(bool, Option<u32>, Vec<u32>)> = None;

    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("card") || !name[4..].chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let dir = entry.path();
        let Ok(stream0) = fs::read_to_string(dir.join("stream0")) else {
            continue;
        };
        let usbid_match = fs::read_to_string(dir.join("usbid"))
            .is_ok_and(|id| id.trim().eq_ignore_ascii_case(&target_usbid));
        let header_match = stream0.to_ascii_lowercase().contains("minifuse");
        if !usbid_match && !header_match {
            continue;
        }
        let serial_match = !serial.is_empty() && stream0.contains(serial);
        let (current, available) = parse_alsa_stream0(&stream0);
        if best.is_none() || (serial_match && !best.as_ref().is_some_and(|b| b.0)) {
            best = Some((serial_match, current, available));
            if serial_match {
                break;
            }
        }
    }

    best.map_or((None, Vec::new()), |(_, current, available)| {
        (current, available)
    })
}

/// Parses an ALSA USB audio `stream0` file for active and supported sample rates.
pub(crate) fn parse_alsa_stream0(text: &str) -> (Option<u32>, Vec<u32>) {
    let mut available = Vec::new();
    let mut current = None;
    let mut running = false;

    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Status:") {
            running = rest.trim().eq_ignore_ascii_case("Running");
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("Rates:") {
            for part in rest.split(',') {
                if let Ok(rate) = part.trim().parse::<u32>()
                    && rate > 0
                {
                    available.push(rate);
                }
            }
            continue;
        }
        if running && current.is_none() {
            if let Some(rest) = trimmed.strip_prefix("Momentary freq =") {
                if let Some(raw) = rest
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<f64>().ok())
                {
                    current = Some(snap_rate(raw));
                }
            } else if let Some(rest) = trimmed
                .strip_prefix("Rate =")
                .or_else(|| trimmed.strip_prefix("Frequency ="))
                && let Some(rate) = rest
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u32>().ok())
                && rate > 0
            {
                current = Some(rate);
            }
        }
    }

    available.sort_unstable();
    available.dedup();
    (current, available)
}

fn snap_rate(freq: f64) -> u32 {
    if let Some(&nearest) = STANDARD_RATES
        .iter()
        .find(|&&std_rate| (freq - f64::from(std_rate)).abs() <= f64::from(std_rate) * 0.01)
    {
        nearest
    } else {
        freq.round().max(1.0) as u32
    }
}

fn query_pw_metadata_rate() -> Option<u32> {
    parse_pw_metadata_rate(&query_pw_metadata()?)
}

fn query_pw_metadata() -> Option<String> {
    let output = Command::new("pw-metadata")
        .args(["-n", "settings", "0"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn metadata_number(text: &str, key: &str) -> Option<u32> {
    text.lines()
        .filter_map(|line| metadata_value(line, key))
        .filter_map(|value| value.parse().ok())
        .next_back()
}

/// Extracts `clock.force-rate` (if > 0) or `clock.rate` from `pw-metadata` output.
pub(crate) fn parse_pw_metadata_rate(text: &str) -> Option<u32> {
    let mut forced = None;
    let mut clock = None;
    for line in text.lines() {
        if let Some(value) = metadata_value(line, "clock.force-rate")
            && let Ok(rate) = value.parse::<u32>()
            && rate > 0
        {
            forced = Some(rate);
        } else if let Some(value) = metadata_value(line, "clock.rate")
            && let Ok(rate) = value.parse::<u32>()
            && rate > 0
        {
            clock = Some(rate);
        }
    }
    forced.or(clock)
}

fn metadata_value<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let marker = format!("key:'{key}'");
    let at = line.find(&marker)?;
    let rest = &line[at + marker.len()..];
    let val_at = rest.find("value:'")?;
    let val = &rest[val_at + "value:'".len()..];
    let end = val.find('\'')?;
    Some(val[..end].trim())
}

fn query_pactl_minifuse_rate() -> Option<u32> {
    let output = Command::new("pactl")
        .args(["-f", "json", "list", "sinks"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_pactl_minifuse_rate(&String::from_utf8_lossy(&output.stdout))
}

#[derive(Deserialize)]
struct PactlSink {
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    sample_specification: String,
    #[serde(default)]
    properties: std::collections::HashMap<String, String>,
}

pub(crate) fn parse_pactl_minifuse_rate(json: &str) -> Option<u32> {
    let sinks: Vec<PactlSink> = serde_json::from_str(json).ok()?;
    let sink = sinks
        .into_iter()
        .filter(|s| {
            let vendor = s
                .properties
                .get("device.vendor.id")
                .map(|v| v.trim_start_matches("0x"));
            let product = s
                .properties
                .get("device.product.id")
                .map(|v| v.trim_start_matches("0x"));
            let id_match = vendor.is_some_and(|v| v.eq_ignore_ascii_case("1c75"))
                && product.is_some_and(|p| p.eq_ignore_ascii_case("af80"));
            let name_match = s.name.to_ascii_lowercase().contains("minifuse")
                || s.description.to_ascii_lowercase().contains("minifuse");
            id_match || name_match
        })
        .max_by_key(|s| {
            let low = s.name.to_ascii_lowercase();
            (low.contains("line1"), !low.contains("line2"))
        })?;
    if let Some(rate) = sink
        .properties
        .get("audio.rate")
        .and_then(|r| r.parse::<u32>().ok())
        .filter(|&r| r > 0)
    {
        return Some(rate);
    }
    sink.sample_specification
        .split_whitespace()
        .find_map(|tok| tok.strip_suffix("Hz").and_then(|n| n.parse::<u32>().ok()))
        .filter(|&r| r > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_alsa_stream0_running_and_rates() {
        let sample = "\
Arturia MiniFuse 1 at usb-0000:00:14.0-1, high speed : USB Audio

Playback:
  Status: Running
    Interface = 1
    Momentary freq = 48002 Hz (0x6.0010)
  Interface 1
    Rates: 44100, 48000, 88200, 96000
  Interface 1
    Rates: 96000, 176400, 192000
";
        let (current, available) = parse_alsa_stream0(sample);
        assert_eq!(current, Some(48_000));
        assert_eq!(
            available,
            vec![44_100, 48_000, 88_200, 96_000, 176_400, 192_000]
        );
    }

    #[test]
    fn parses_alsa_stream0_stopped() {
        let sample = "\
Playback:
  Status: Stop
  Interface 1
    Rates: 48000, 44100
";
        let (current, available) = parse_alsa_stream0(sample);
        assert_eq!(current, None);
        assert_eq!(available, vec![44_100, 48_000]);
    }

    #[test]
    fn reads_the_configured_and_forced_quantum_separately() {
        let text = "update: id:0 key:'clock.quantum' value:'1024' type:''\n\
                    update: id:0 key:'clock.min-quantum' value:'256' type:''\n\
                    update: id:0 key:'clock.force-quantum' value:'0' type:''";
        assert_eq!(metadata_number(text, "clock.quantum"), Some(1024));
        assert_eq!(metadata_number(text, "clock.force-quantum"), Some(0));
        assert_eq!(metadata_number(text, "clock.max-quantum"), None);
    }

    #[test]
    fn parses_pw_metadata_prefers_force_rate() {
        let meta = "\
Found \"settings\" metadata 31
update: id:0 key:'clock.rate' value:'48000' type:''
update: id:0 key:'clock.force-rate' value:'96000' type:''
";
        assert_eq!(parse_pw_metadata_rate(meta), Some(96_000));

        let unforced = "\
update: id:0 key:'clock.rate' value:'44100' type:''
update: id:0 key:'clock.force-rate' value:'0' type:''
";
        assert_eq!(parse_pw_metadata_rate(unforced), Some(44_100));
    }

    #[test]
    fn parses_pactl_minifuse_rate_json() {
        let json = r#"[
            {
                "name": "auto_null",
                "description": "Dummy Output",
                "sample_specification": "float32le 2ch 48000Hz",
                "properties": { "audio.rate": "48000" }
            },
            {
                "name": "alsa_output.usb-Arturia_MiniFuse_1-00.analog-stereo",
                "description": "MiniFuse 1 Analog Stereo",
                "sample_specification": "s32le 2ch 96000Hz",
                "properties": { "device.vendor.id": "1c75", "device.product.id": "af80" }
            }
        ]"#;
        assert_eq!(parse_pactl_minifuse_rate(json), Some(96_000));
    }
}
