//! Lightweight direct TCP client for the local ADB server (`127.0.0.1:5037`).
//! Avoids spawning short-lived `adb.exe` child processes for high-frequency `get-state`,
//! `connect`, `disconnect`, and `shell,v2` calls while automatically falling back to
//! `adb.exe` if the local ADB daemon is not yet running.

use std::io::{self, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream};
use std::time::{Duration, Instant};

const ADB_SERVER_PORT: u16 = 5037;
const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;

// ADB shell v2 packet IDs
const ID_STDOUT: u8 = 1;
const ID_STDERR: u8 = 2;
const ID_EXIT: u8 = 3;

#[derive(Debug, PartialEq, Eq)]
pub enum AdbProtoErr {
    /// Local ADB server (127.0.0.1:5037) is not running or refused connection.
    ServerUnavailable,
    /// Server replied `FAIL` with an ADB error message.
    Fail(String),
    /// Timed out waiting for response.
    Timeout,
    /// Unexpected I/O or protocol framing error.
    Io(String),
}

fn default_addr() -> SocketAddr {
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, ADB_SERVER_PORT))
}

fn map_io_err(e: io::Error) -> AdbProtoErr {
    match e.kind() {
        ErrorKind::TimedOut | ErrorKind::WouldBlock => AdbProtoErr::Timeout,
        ErrorKind::ConnectionRefused => AdbProtoErr::ServerUnavailable,
        _ => AdbProtoErr::Io(e.to_string()),
    }
}

fn connect_to(addr: SocketAddr, deadline: Instant) -> Result<TcpStream, AdbProtoErr> {
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        return Err(AdbProtoErr::Timeout);
    }
    let conn_timeout = rem.min(Duration::from_millis(350));
    let stream = TcpStream::connect_timeout(&addr, conn_timeout).map_err(|e| match e.kind() {
        ErrorKind::ConnectionRefused => AdbProtoErr::ServerUnavailable,
        ErrorKind::TimedOut | ErrorKind::WouldBlock => AdbProtoErr::ServerUnavailable,
        _ => AdbProtoErr::Io(e.to_string()),
    })?;
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

fn apply_remaining_timeout(stream: &TcpStream, deadline: Instant) -> Result<(), AdbProtoErr> {
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        return Err(AdbProtoErr::Timeout);
    }
    let _ = stream.set_read_timeout(Some(rem));
    let _ = stream.set_write_timeout(Some(rem));
    Ok(())
}

fn read_exact_or_err<R: Read>(stream: &mut R, buf: &mut [u8]) -> Result<(), AdbProtoErr> {
    stream.read_exact(buf).map_err(map_io_err)
}

fn parse_hex4(bytes: &[u8; 4]) -> Result<usize, AdbProtoErr> {
    let s = std::str::from_utf8(bytes).map_err(|_| AdbProtoErr::Io("invalid hex4".to_string()))?;
    usize::from_str_radix(s, 16).map_err(|_| AdbProtoErr::Io(format!("bad hex4: {}", s)))
}

fn format_request(req: &str) -> Result<String, AdbProtoErr> {
    if req.len() > 0xFFFF {
        return Err(AdbProtoErr::Io("request too long".to_string()));
    }
    Ok(format!("{:04x}{}", req.len(), req))
}

fn read_length_prefixed<R: Read>(stream: &mut R) -> Result<String, AdbProtoErr> {
    let mut len_buf = [0u8; 4];
    read_exact_or_err(stream, &mut len_buf)?;
    let len = parse_hex4(&len_buf)?;
    if len > MAX_FRAME_BYTES {
        return Err(AdbProtoErr::Io("frame too large".to_string()));
    }
    let mut data = vec![0u8; len];
    if len > 0 {
        read_exact_or_err(stream, &mut data)?;
    }
    Ok(String::from_utf8_lossy(&data).into_owned())
}

fn read_status_reply<R: Read>(stream: &mut R) -> Result<(), AdbProtoErr> {
    let mut status = [0u8; 4];
    read_exact_or_err(stream, &mut status)?;
    if &status == b"OKAY" {
        Ok(())
    } else if &status == b"FAIL" {
        let msg = read_length_prefixed(stream).unwrap_or_else(|_| "unknown failure".to_string());
        Err(AdbProtoErr::Fail(msg))
    } else {
        Err(AdbProtoErr::Io(format!(
            "unexpected status: {:?}",
            String::from_utf8_lossy(&status)
        )))
    }
}

fn send_request(stream: &mut TcpStream, req: &str, deadline: Instant) -> Result<(), AdbProtoErr> {
    let framed = format_request(req)?;
    apply_remaining_timeout(stream, deadline)?;
    stream.write_all(framed.as_bytes()).map_err(map_io_err)?;
    stream.flush().map_err(map_io_err)?;
    read_status_reply(stream)
}

fn read_shell_v2_packets<R: Read>(
    stream: &mut R,
    mut before_read: impl FnMut(&mut R) -> Result<(), AdbProtoErr>,
) -> Result<(i32, String, String), AdbProtoErr> {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut exit_code: i32 = 0;

    loop {
        before_read(stream)?;
        let mut hdr = [0u8; 5];
        match stream.read_exact(&mut hdr) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(map_io_err(e)),
        }
        let pkt_id = hdr[0];
        let pkt_len = u32::from_le_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
        if pkt_len > MAX_FRAME_BYTES {
            return Err(AdbProtoErr::Io("shell,v2 packet too large".to_string()));
        }
        let mut payload = vec![0u8; pkt_len];
        if pkt_len > 0 {
            before_read(stream)?;
            read_exact_or_err(stream, &mut payload)?;
        }
        match pkt_id {
            ID_STDOUT => stdout.extend_from_slice(&payload),
            ID_STDERR => stderr.extend_from_slice(&payload),
            ID_EXIT => {
                if let Some(&code) = payload.first() {
                    exit_code = code as i32;
                }
            }
            _ => {}
        }
    }

    Ok((
        exit_code,
        String::from_utf8_lossy(&stdout).into_owned(),
        String::from_utf8_lossy(&stderr).into_owned(),
    ))
}

fn host_query_at(addr: SocketAddr, req: &str, timeout_ms: u64) -> Result<String, AdbProtoErr> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(100));
    let mut stream = connect_to(addr, deadline)?;
    send_request(&mut stream, req, deadline)?;
    apply_remaining_timeout(&stream, deadline)?;
    read_length_prefixed(&mut stream)
}

fn host_command_at(addr: SocketAddr, req: &str, timeout_ms: u64) -> Result<(), AdbProtoErr> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(100));
    let mut stream = connect_to(addr, deadline)?;
    send_request(&mut stream, req, deadline)
}

fn shell_v2_at(
    addr: SocketAddr,
    serial: &str,
    cmd: &str,
    timeout_ms: u64,
) -> Result<(i32, String, String), AdbProtoErr> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(100));
    let mut stream = connect_to(addr, deadline)?;
    send_request(&mut stream, &format!("host:transport:{}", serial), deadline)?;
    send_request(&mut stream, &format!("shell,v2:{}", cmd), deadline)?;
    read_shell_v2_packets(&mut stream, |s| apply_remaining_timeout(s, deadline))
}

pub fn get_state(serial: &str, timeout_ms: u64) -> Result<String, AdbProtoErr> {
    host_query_at(
        default_addr(),
        &format!("host-serial:{}:get-state", serial),
        timeout_ms,
    )
}

pub fn connect(target_addr: &str, timeout_ms: u64) -> Result<String, AdbProtoErr> {
    host_query_at(
        default_addr(),
        &format!("host:connect:{}", target_addr),
        timeout_ms,
    )
}

pub fn disconnect(target_addr: &str, timeout_ms: u64) -> Result<String, AdbProtoErr> {
    host_query_at(
        default_addr(),
        &format!("host:disconnect:{}", target_addr),
        timeout_ms,
    )
}

pub fn forward(
    serial: &str,
    local: &str,
    remote: &str,
    timeout_ms: u64,
) -> Result<(), AdbProtoErr> {
    host_command_at(
        default_addr(),
        &format!("host-serial:{}:forward:{};{}", serial, local, remote),
        timeout_ms,
    )
}

pub fn kill_forward(serial: &str, local: &str, timeout_ms: u64) -> Result<(), AdbProtoErr> {
    host_command_at(
        default_addr(),
        &format!("host-serial:{}:killforward:{}", serial, local),
        timeout_ms,
    )
}

pub fn shell_v2(
    serial: &str,
    cmd: &str,
    timeout_ms: u64,
) -> Result<(i32, String, String), AdbProtoErr> {
    shell_v2_at(default_addr(), serial, cmd, timeout_ms)
}

/// Opens a long-lived raw `shell:<cmd>` stream through the local ADB server.
///
/// Unlike [`shell_v2`], the returned stream stays open for as long as the caller keeps
/// it: the device-side process (e.g. `app_process com.genymobile.scrcpy.Server`) lives
/// exactly as long as this socket. Closing it terminates the remote process.
///
/// This avoids spawning `adb.exe` for long-running device processes, which is both
/// faster (one loopback handshake, no child process) and far more reliable inside a
/// GUI app: no console handles, no CRT startup, no `AdminDebug` stderr plumbing.
pub fn open_shell_stream(
    serial: &str,
    cmd: &str,
    timeout_ms: u64,
) -> Result<TcpStream, AdbProtoErr> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(100));
    let mut stream = connect_to(default_addr(), deadline)?;
    send_request(&mut stream, &format!("host:transport:{}", serial), deadline)?;
    send_request(&mut stream, &format!("shell:{}", cmd), deadline)?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(None);
    let _ = stream.set_write_timeout(Some(Duration::from_millis(1500)));
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn push_v2_pkt(buf: &mut Vec<u8>, id: u8, payload: &[u8]) {
        buf.push(id);
        buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        buf.extend_from_slice(payload);
    }

    #[test]
    fn framing_and_status_replies_parse_okay_and_fail() {
        assert_eq!(
            format_request("host:connect:192.168.1.200:5555").unwrap(),
            "001fhost:connect:192.168.1.200:5555"
        );

        let mut ok_cur = Cursor::new(b"OKAY0006device".to_vec());
        read_status_reply(&mut ok_cur).unwrap();
        assert_eq!(read_length_prefixed(&mut ok_cur).unwrap(), "device");

        let mut fail_cur = Cursor::new(b"FAIL000eoffline device".to_vec());
        assert_eq!(
            read_status_reply(&mut fail_cur).unwrap_err(),
            AdbProtoErr::Fail("offline device".to_string())
        );
    }

    #[test]
    fn shell_v2_demuxes_stdout_stderr_and_exit_code() {
        let mut wire = Vec::new();
        push_v2_pkt(&mut wire, ID_STDOUT, b"hi ");
        push_v2_pkt(&mut wire, ID_STDERR, b"warn\n");
        push_v2_pkt(&mut wire, ID_STDOUT, b"tv\n");
        push_v2_pkt(&mut wire, ID_EXIT, &[7u8]);

        let mut cur = Cursor::new(wire);
        let (rc, out, err) = read_shell_v2_packets(&mut cur, |_| Ok(())).unwrap();
        assert_eq!(rc, 7);
        assert_eq!(out, "hi tv\n");
        assert_eq!(err, "warn\n");
    }
}
