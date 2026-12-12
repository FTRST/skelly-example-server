//! Linux host adapter for the SVI Animated Skelly.
//!
//! Replaces the macOS `MacHost` (blueutil / SwitchAudioSource / system_profiler / say) with
//! BlueZ + PulseAudio + espeak-ng:
//! - pair/connect/state/services  -> `bluetoothctl`
//! - OS output + audio_bt         -> `pactl`
//! - speech                       -> `espeak-ng`
//!
//! The onboard BCM43438 on a Pi 3B is dual-mode (BR/EDR + LE), so one `hci0` serves both the
//! BLE control link and the classic A2DP sink.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use skelly_ble::{Config, Host};

fn sh(args: &[&str]) -> String {
    match Command::new(args[0]).args(&args[1..]).output() {
        Ok(out) => {
            let mut s = String::from_utf8_lossy(&out.stdout).to_string();
            s.push_str(&String::from_utf8_lossy(&out.stderr));
            s.trim().to_string()
        }
        Err(e) => format!("__ERR__ {e}"),
    }
}

pub struct LinuxHost {
    mac: String,
}

impl LinuxHost {
    pub fn new(mac: &str) -> Self {
        LinuxHost { mac: mac.to_string() }
    }

    pub fn default_skelly() -> Self {
        LinuxHost::new(skelly_ble::CLASSIC_MAC)
    }

    fn info(&self) -> String {
        sh(&["bluetoothctl", "info", &self.mac])
    }

    fn sink(&self) -> Option<String> {
        let out = sh(&["pactl", "list", "short", "sinks"]);
        let needle = self.mac.to_lowercase().replace(':', "_");
        out.lines()
            .find(|l| {
                let low = l.to_lowercase();
                low.contains(&needle) || low.contains(&self.mac.to_lowercase())
            })
            .and_then(|l| l.split_whitespace().nth(1).map(|s| s.to_string()))
    }

    fn default_sink(&self) -> String {
        sh(&["pactl", "get-default-sink"])
    }
}

impl Host for LinuxHost {
    fn paired(&self) -> bool {
        self.info().contains("Paired: yes")
    }

    fn unpair(&self) -> Result<(), String> {
        sh(&["bluetoothctl", "remove", &self.mac]);
        Ok(())
    }

    fn pair(&self, pin: &str) -> Result<bool, String> {
        // BlueZ needs (a) pairable=on, (b) a BR/EDR inquiry so the classic name exists as a
        // device, and (c) the PIN agent. The box's classic radio only advertises inside the
        // FD window, so scan right after the arm and pair in short bursts.
        let _ = sh(&["bluetoothctl", "pairable", "on"]);
        let _ = sh(&["bluetoothctl", "--timeout", "3", "scan", "bredr"]);
        for _ in 0..8 {
            let script = format!(
                "set timeout 1.5\nspawn bluetoothctl\nsend \"pair {mac}\\r\"\nexpect {{\n  -re \"PIN code:\" {{ send \"{pin}\\r\"; exp_continue }}\n  -re \"Pairing successful\" {{ }}\n  -re \"Failed to pair\" {{ }}\n  -re \"not available\" {{ }}\n  timeout {{ }}\n}}\nsend \"quit\\r\"\nexpect eof\n",
                mac = self.mac,
                pin = pin
            );
            let _ = sh(&["expect", "-c", &script]);
            if self.paired() {
                return Ok(true);
            }
            std::thread::sleep(Duration::from_millis(300));
        }
        Ok(false)
    }

    fn connect_nonblocking(&self, timeout: Duration) -> Result<bool, String> {
        let mut child = Command::new("bluetoothctl")
            .args(["connect", &self.mac])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("spawn bluetoothctl: {e}"))?;
        let start = Instant::now();
        let mut connected = false;
        while start.elapsed() < timeout {
            if self.is_connected() {
                connected = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(600));
        }
        let _ = child.kill();
        Ok(connected)
    }

    fn is_connected(&self) -> bool {
        self.info().contains("Connected: yes")
    }

    fn services(&self) -> Option<String> {
        if !self.is_connected() {
            return None;
        }
        let info = self.info();
        let low = info.to_lowercase();
        let a2dp = low.contains("0000110d") || low.contains("0000110b") || low.contains("a2dp");
        let avrcp = low.contains("0000110e") || low.contains("avrcp");
        if a2dp {
            Some(if avrcp {
                "Services: AVRCP A2DP ACL".to_string()
            } else {
                "Services: A2DP ACL".to_string()
            })
        } else {
            Some("Services: ACL".to_string())
        }
    }

    fn set_output(&self, _name: &str) -> Result<(), String> {
        // PulseAudio discovers the bluez sink just after the classic link attaches; wait for it.
        let mut sink = None;
        for _ in 0..16 {
            sink = self.sink();
            if sink.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        let sink = sink.ok_or_else(|| "no A2DP sink in pactl — is pulseaudio-module-bluetooth loaded?".to_string())?;
        let out = sh(&["pactl", "set-default-sink", &sink]);
        if out.starts_with("__ERR__") {
            return Err(out);
        }
        Ok(())
    }

    fn current_output(&self) -> String {
        // PulseAudio names the sink by MAC (`bluez_sink…`); its Description is the friendly
        // name the box advertises (`Animated Skelly(Live)`), which is what route attestation
        // compares against.
        let def = self.default_sink();
        let listing = sh(&["pactl", "list", "sinks"]);
        let mut lines = listing.lines();
        while let Some(line) = lines.next() {
            if line.trim() == format!("Name: {def}") {
                for follow in lines.by_ref() {
                    if let Some(desc) = follow.trim().strip_prefix("Description:") {
                        return desc.trim().to_string();
                    }
                    if follow.trim().starts_with("Name:") {
                        break;
                    }
                }
                break;
            }
        }
        def
    }

    fn audio_bt(&self) -> bool {
        let cur = self.default_sink().to_lowercase();
        cur.contains("bluez") || cur.contains("a2dp")
    }

    fn speak(&self, text: &str) -> Result<(), String> {
        let out = sh(&["espeak-ng", "-v", "en", text]);
        if out.starts_with("__ERR__") {
            return Err(out);
        }
        Ok(())
    }

    fn profiles_raw(&self) -> String {
        self.info()
    }
}
