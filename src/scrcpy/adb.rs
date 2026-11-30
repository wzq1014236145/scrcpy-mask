use adb_client::{ADBDeviceExt, server_device::ADBServerDevice};
use rust_i18n::t;
use serde::Serialize;
use tokio::{
    sync::mpsc::{self, UnboundedSender},
    task::JoinHandle,
};

use std::io::{Read, Result as IoResult, Write};
use std::{
    fs::File,
    io::Cursor,
    net::{Ipv4Addr, SocketAddrV4, TcpStream},
    path::Path,
    time::Duration,
};

#[derive(Clone, Debug, Serialize)]
pub struct Device {
    pub id: String,
    pub status: String,
}

impl Device {
    fn new_server_device(id: &str) -> ADBServerDevice {
        ADBServerDevice::new(id.to_string(), None)
    }

    pub fn push(id: &str, src: &str, des: &str) -> Result<(), String> {
        let mut device = Device::new_server_device(id);
        let mut input = File::open(Path::new(src))
            .map_err(|e| format!("{} '{}': {}", t!("adb.failedToOpenFile"), src, e))?;
        device.push(&mut input, des).map_err(|e| {
            format!(
                "{} '{}' to '{}': {}",
                t!("adb.failedToPushFile"),
                src,
                des,
                e
            )
        })?;
        Ok(())
    }

    pub fn pull(id: &str, src: String, output: &mut dyn Write) -> Result<(), String> {
        let mut device = Device::new_server_device(id);
        device.pull(&src, output).map_err(|e| {
            format!(
                "{} '{}': {}",
                t!("adb.failedToPullFile", file => src),
                id,
                e
            )
        })
    }

    pub fn reverse(id: &str, remote: &str, local: &str) -> Result<(), String> {
        let mut device = Device::new_server_device(id);
        device
            .reverse(remote.to_string(), local.to_string())
            .map_err(|e| {
                format!(
                    "{}: {}",
                    t!("adb.reverseFailed", remote => remote, local => local),
                    e
                )
            })
    }

    pub fn forward(id: &str, local: &str, remote: &str) -> Result<(), String> {
        let mut device = Device::new_server_device(id);
        device
            .forward(remote.to_string(), local.to_string())
            .map_err(|e| {
                format!(
                    "{}: {}",
                    t!("adb.forwardFailed", local => local, remote => remote),
                    e
                )
            })
    }

    pub fn shell_process<S>(id: &str, shell_args: S) -> JoinHandle<Result<(), String>>
    where
        S: IntoIterator,
        S::Item: Into<String>,
    {
        let mut device = Device::new_server_device(id);
        let shell_args: Vec<String> = shell_args.into_iter().map(|s| s.into()).collect();
        let command = shell_args.join(" ");

        let (tx, mut rx) = mpsc::unbounded_channel();
        let h: JoinHandle<Result<(), String>> = tokio::task::spawn_blocking(move || {
            let mut writer = ChannelWriter { sender: tx };
            device
                .shell_command(&command, Some(&mut writer), None)
                .map(|_| ())
                .map_err(|e| {
                    let msg = format!("{}: {}", t!("adb.adbShellCommandFailed"), e);
                    log::error!("[Adb] {}", msg);
                    msg
                })
        });

        tokio::spawn(async move {
            while let Some(line) = rx.recv().await {
                log::info!("[Adb] {}", line);
            }
        });

        h
    }

    pub fn shell<S>(id: &str, shell_args: S, output: &mut dyn Write) -> Result<(), String>
    where
        S: IntoIterator,
        S::Item: Into<String>,
    {
        let mut device = Device::new_server_device(id);
        let shell_args: Vec<String> = shell_args.into_iter().map(|s| s.into()).collect();
        let command = shell_args.join(" ");
        device
            .shell_command(&command, Some(output), None)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    pub fn shell_logged<S>(id: &str, shell_args: S) -> Result<(), String>
    where
        S: IntoIterator,
        S::Item: Into<String>,
    {
        let mut output = Vec::<u8>::new();
        Self::shell(id, shell_args, &mut output)?;
        for line in String::from_utf8_lossy(&output).lines() {
            if !line.trim().is_empty() {
                log::info!("[Adb] {}", line);
            }
        }
        Ok(())
    }

    pub fn screen_size(id: &str) -> Result<(u32, u32), String> {
        let mut device = Device::new_server_device(id);

        let mut output: Vec<u8> = Vec::new();
        let mut cursor = Cursor::new(&mut output);
        device
            .shell_command(&"wm size", Some(&mut cursor), None)
            .map_err(|e| format!("{}: {}", t!("adb.adbShellCommandFailed"), e))?;

        let stdout = String::from_utf8_lossy(&output);
        for line in stdout.lines() {
            if let Some(rest) = line.strip_prefix("Physical size: ") {
                let mut parts = rest.trim().split('x');
                let width = parts
                    .next()
                    .ok_or(t!("adb.missingWidth"))?
                    .parse::<u32>()
                    .map_err(|e| format!("{}: {}", t!("adb.parseWidthFailed"), e))?;

                let height = parts
                    .next()
                    .ok_or(t!("adb.missingHeight"))?
                    .parse::<u32>()
                    .map_err(|e| format!("{}: {}", t!("adb.parseHeightFailed"), e))?;
                return Ok((width, height));
            }
        }
        Err(t!("adb.getScreenSizeFailed").to_string())
    }
}

/// A client for the local adb server (smart-socket protocol).
///
/// Device-listing, connect, pair and kill are implemented directly against
/// the server socket instead of through the `adb_client` crate, because the
/// crate chokes on two real-world cases (verified against platform-tools 37):
///
/// - `host:devices` lines whose serial contains a space: wireless-debugging
///   devices auto-connected over mDNS get deduplicated by adb as
///   `adb-<guid> (2)._adb-tls-connect._tcp`, which fails the crate's
///   `^(\S+)\t(\w+)$` regex and makes the WHOLE device list error out
///   ("Regex parsing error: missing field");
/// - `host:connect:` / `host:pair:` are *services* (see AOSP `services.cpp`):
///   after `OKAY`, a failure is reported as `FAIL` + hex-length + reason. The
///   crate reads those 4 bytes as a hex length, so every failure surfaces as
///   the meaningless "invalid digit found in string" instead of the actual
///   reason.
pub struct Adb {
    pub adb_path: String,
    /// Address of the local adb server (honors `ANDROID_ADB_SERVER_HOST/PORT`).
    server_addr: SocketAddrV4,
}

impl Adb {
    pub fn check_adb_path(adb_path: &str) -> Result<(), String> {
        let path = Path::new(adb_path);
        if path.is_absolute() || path.components().count() > 1 {
            if path.is_file() {
                return Ok(());
            }
            return Err(format!("{}: {}", t!("adb.adbNotFound"), adb_path));
        }

        match which::which(adb_path) {
            Ok(path) if path.is_file() => Ok(()),
            _ => Err(format!("{}: {}", t!("adb.adbNotFound"), adb_path)),
        }
    }

    pub fn new(adb_path: String) -> Adb {
        let host =
            std::env::var("ANDROID_ADB_SERVER_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
        let ip: Ipv4Addr = host.parse().unwrap_or(Ipv4Addr::new(127, 0, 0, 1));

        let port = std::env::var("ANDROID_ADB_SERVER_PORT")
            .ok()
            .and_then(|val| val.parse::<u16>().ok())
            .unwrap_or(5037);

        Self {
            server_addr: SocketAddrV4::new(ip, port),
            adb_path,
        }
    }

    /// Open a TCP connection to the adb server, starting the server via the
    /// adb CLI if it is not running yet.
    fn connect_to_server(&self) -> Result<TcpStream, String> {
        if let Ok(stream) = TcpStream::connect(self.server_addr) {
            return Ok(stream);
        }

        let mut command = std::process::Command::new(&self.adb_path);
        command.arg("start-server");
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            // CREATE_NO_WINDOW: never flash a console prompt
            command.creation_flags(0x08000000);
        }
        let output = command
            .output()
            .map_err(|e| format!("{}: {}", t!("adb.adbNotFound"), e))?;
        if !output.status.success() {
            return Err(format!(
                "{}: {}",
                t!("adb.adbServerUnreachable"),
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }

        TcpStream::connect(self.server_addr)
            .map_err(|e| format!("{}: {}", t!("adb.adbServerUnreachable"), e))
    }

    /// Send a hex-length-prefixed host command and read the response.
    ///
    /// After the initial `OKAY`/`FAIL` status, `expect_body` controls whether a
    /// hex-length-prefixed payload is expected. Service commands (`connect`,
    /// `pair`) report failures *after* `OKAY` as `FAIL` + hex-length + reason,
    /// which is handled here.
    fn host_command(&self, command: &str, expect_body: bool) -> Result<Vec<u8>, String> {
        let mut stream = self.connect_to_server()?;
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .and_then(|_| stream.set_write_timeout(Some(Duration::from_secs(10))))
            .map_err(|e| e.to_string())?;

        let request = format!("{:04x}{}", command.len(), command);
        stream.write_all(request.as_bytes()).map_err(|e| e.to_string())?;

        let mut status = [0u8; 4];
        stream.read_exact(&mut status).map_err(|e| e.to_string())?;
        match status.as_ref() {
            b"OKAY" => {}
            b"FAIL" => {
                let reason = read_hexlen_body(&mut stream)?;
                return Err(String::from_utf8_lossy(&reason).trim().to_string());
            }
            _ => {
                return Err(format!(
                    "{}: {:?}",
                    t!("adb.adbUnexpectedResponse"),
                    String::from_utf8_lossy(&status)
                ))
            }
        }

        if !expect_body {
            // e.g. `host:kill`: the server closes the connection right after OKAY.
            return Ok(Vec::new());
        }

        let body = read_service_body(&mut stream)?;
        Ok(body)
    }

    pub fn devices(&mut self) -> Result<Vec<Device>, String> {
        // Serials may contain spaces (see struct docs), so parse each line
        // loosely instead of letting one odd entry fail the whole list.
        let body = self.host_command("host:devices", true)?;
        Ok(parse_devices_body(&body))
    }

    pub fn kill_server(&mut self) -> Result<(), String> {
        self.host_command("host:kill", false)
            .map(|_| ())
            .map_err(|e| format!("{}: {}", t!("adb.killServerFailed"), e))
    }

    pub fn restart_server(&mut self) -> Result<Vec<Device>, String> {
        self.kill_server()?;
        self.devices()
    }

    pub fn connect_device(&mut self, address: &str) -> Result<(), String> {
        let socket_addr = address
            .parse::<SocketAddrV4>()
            .map_err(|e| format!("{}: {}", t!("adb.parseDeviceAddressFailed"), e))?;

        let response = self
            .host_command(&format!("host:connect:{socket_addr}"), true)
            .map_err(|e| format!("{} '{}': {}", t!("adb.connectDeviceFailed"), address, e))?;
        let response = String::from_utf8_lossy(&response);
        if response.starts_with("connected to") || response.starts_with("already connected to") {
            Ok(())
        } else {
            Err(format!(
                "{} '{}': {}",
                t!("adb.connectDeviceFailed"),
                address,
                response.trim()
            ))
        }
    }

    pub fn pair_device(&mut self, address: &str, code: &str) -> Result<(), String> {
        let socket_addr = address
            .parse::<SocketAddrV4>()
            .map_err(|e| format!("{}: {}", t!("adb.parseDeviceAddressFailed"), e))?;

        let response = self
            .host_command(&format!("host:pair:{code}:{socket_addr}"), true)
            .map_err(|e| format!("{} '{}': {}", t!("adb.pairFailed"), address, e))?;
        let response = String::from_utf8_lossy(&response);
        if response.starts_with("Successfully paired to") {
            Ok(())
        } else {
            Err(format!(
                "{} '{}': {}",
                t!("adb.pairFailed"),
                address,
                response.trim()
            ))
        }
    }
}

/// Read a hex-length-prefixed payload (the smart-socket string format, see
/// AOSP `adb_io.cpp: SendProtocolString`).
fn read_hexlen_body(stream: &mut TcpStream) -> Result<Vec<u8>, String> {
    let mut len_bytes = [0u8; 4];
    stream
        .read_exact(&mut len_bytes)
        .map_err(|e| format!("connection to adb server broken: {e}"))?;
    let len = usize::from_str_radix(String::from_utf8_lossy(&len_bytes).trim(), 16)
        .map_err(|e| format!("invalid adb response length: {e}"))?;
    let mut body = vec![0u8; len];
    if len > 0 {
        stream
            .read_exact(&mut body)
            .map_err(|e| format!("connection to adb server broken: {e}"))?;
    }
    Ok(body)
}

/// Read the payload a service produces after `OKAY`: either a plain
/// hex-length-prefixed body (success), or `FAIL` + hex-length + reason
/// (failure — see AOSP `adb_io.cpp: SendFail`).
fn read_service_body(stream: &mut TcpStream) -> Result<Vec<u8>, String> {
    let mut peek = [0u8; 4];
    stream
        .read_exact(&mut peek)
        .map_err(|e| format!("connection to adb server broken: {e}"))?;
    if &peek == b"FAIL" {
        let reason = read_hexlen_body(stream)?;
        return Err(String::from_utf8_lossy(&reason).trim().to_string());
    }
    let len = usize::from_str_radix(String::from_utf8_lossy(&peek).trim(), 16)
        .map_err(|e| format!("invalid adb response length: {e}"))?;
    let mut body = vec![0u8; len];
    if len > 0 {
        stream
            .read_exact(&mut body)
            .map_err(|e| format!("connection to adb server broken: {e}"))?;
    }
    Ok(body)
}

/// Parse the raw `host:devices` response body (lines of `serial\tstate`).
/// Malformed lines are skipped with a warning so one odd entry can never
/// break the whole list.
fn parse_devices_body(body: &[u8]) -> Vec<Device> {
    String::from_utf8_lossy(body)
        .lines()
        .filter_map(|line| {
            let Some((id, status)) = line.split_once('\t') else {
                if !line.trim().is_empty() {
                    log::warn!("[Adb] Unrecognized adb devices line: {line:?}");
                }
                return None;
            };
            if id.is_empty() || status.is_empty() {
                log::warn!("[Adb] Unrecognized adb devices line: {line:?}");
                return None;
            }
            Some(Device {
                id: id.to_string(),
                status: status.trim().to_string(),
            })
        })
        .collect()
}

struct ChannelWriter {
    pub sender: UnboundedSender<String>,
}

impl Write for ChannelWriter {
    fn write(&mut self, buf: &[u8]) -> IoResult<usize> {
        if let Ok(s) = std::str::from_utf8(buf) {
            for line in s.lines() {
                let _ = self.sender.send(line.to_string());
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> IoResult<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_devices_body_handles_mdns_serial_with_spaces() {
        // Raw `host:devices` body captured from platform-tools 37 while a
        // paired wireless-debugging phone was auto-connected twice over mDNS.
        // adb_client 3.2.x rejects the whole list with "Regex parsing error:
        // missing field" because of the " (2)" serial.
        let body = b"adb-326662414679-0jpMxf (2)._adb-tls-connect._tcp\tdevice\n\
                     adb-326662414679-0jpMxf._adb-tls-connect._tcp\tdevice\n";
        let devices = parse_devices_body(body);
        assert_eq!(devices.len(), 2);
        assert_eq!(
            devices[0].id,
            "adb-326662414679-0jpMxf (2)._adb-tls-connect._tcp"
        );
        assert_eq!(devices[0].status, "device");
        assert_eq!(
            devices[1].id,
            "adb-326662414679-0jpMxf._adb-tls-connect._tcp"
        );
        assert_eq!(devices[1].status, "device");
    }

    #[test]
    fn parse_devices_body_skips_malformed_lines() {
        let body =
            b"192.168.1.44:5555\tdevice\nsome garbage line\nemulator-5554\toffline\n\n";
        let devices = parse_devices_body(body);
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].id, "192.168.1.44:5555");
        assert_eq!(devices[0].status, "device");
        assert_eq!(devices[1].id, "emulator-5554");
        assert_eq!(devices[1].status, "offline");
    }
}
