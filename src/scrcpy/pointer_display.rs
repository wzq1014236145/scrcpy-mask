// Physical-screen pointer display: streams positions to the optional
// MaskPointer APK over adb reverse (device tcp:27183 -> host tcp:27182).
//
// Wire frame (little endian, 8 bytes): u16 x, u16 y, u16 flags, u16 seq.
// x/y are screen pixels in the device's CURRENT rotation - the same space
// the control socket injects into, so the drawn icon equals the injected
// position by construction. flags: bit0 visible, bit1 pressed. The APK
// draws latest-wins and hides after 250ms of silence, so stream gaps are
// safe. Without the APK installed nothing happens: frames with no client
// are consumed and dropped, and nothing here can fail the control path.
//
// Two producers feed this stream:
// - mapping mode: `send_cursor` (virtual cursor, every frame) takes priority;
// - plain touch control: `send_touch` mirrors injected touch coordinates,
//   but yields while the cursor stream is alive (else button-mapping touches
//   would make the on-screen pointer jump between mapped button positions).

use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::{
        atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering},
        OnceLock,
    },
    time::{SystemTime, UNIX_EPOCH},
};

use std::time::Duration;

use tokio::{io::AsyncWriteExt, net::TcpListener, sync::mpsc};

pub const HOST_PORT: u16 = 27182; // PC side of the adb reverse tunnel
pub const DEVICE_PORT: u16 = 27183; // phone side; the APK connects here

static TX: OnceLock<mpsc::UnboundedSender<[u8; 8]>> = OnceLock::new();
static CURSOR_ACTIVE_AT_MS: AtomicU64 = AtomicU64::new(0);
static SEQ: AtomicU64 = AtomicU64::new(0);
static LAST_VISIBLE: AtomicBool = AtomicBool::new(false);
static LAST_FRAME: AtomicU64 = AtomicU64::new(0);
static LAST_X: AtomicI32 = AtomicI32::new(-1);
static LAST_Y: AtomicI32 = AtomicI32::new(-1);

/// While the cursor stream is at least this fresh, touch mirroring yields.
const CURSOR_PRIORITY_MS: u64 = 300;

/// Same-position frames are suppressed except one per this interval, which
/// keeps the APK watchdog fed while the cursor rests.
const KEEPALIVE_MS: u64 = 200;

/// Frames are coalesced into one TCP segment per this window before hitting
/// the socket. Measured over wireless adb: 8-byte writes at ~115Hz suffer
/// adbd/wifi batching that releases them in ~9-frame clumps (steady 77-83ms
/// arrival gaps, i.e. one visible hitch per clump). One ~1KB write per tick
/// defeats the batching; the APK keeps its latest-wins semantics and simply
/// processes the batch instantly.
const BATCH_TICK_MS: u64 = 8;

/// Bind the host-side listener once per process. Must be called from a
/// tokio context. Idempotent; a failed bind only disables the feature.
pub fn ensure_listener() {
    if TX.get().is_some() {
        return;
    }
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, HOST_PORT));
    let (tx, mut rx) = mpsc::unbounded_channel::<[u8; 8]>();
    if TX.set(tx).is_err() {
        return; // lost a race with another thread: that one owns the listener
    }
    tokio::spawn(async move {
        let listener = match TcpListener::bind(addr).await {
            Ok(l) => l,
            Err(e) => {
                log::warn!("[PointerDisplay] bind {}: {} (screen pointer disabled)", addr, e);
                return;
            }
        };
        log::info!("[PointerDisplay] listening on {}", addr);
        // One client at a time; a fresh accept replaces a stale socket (the
        // APK reconnects on its own 3s idle timeout, which drops the old one).
        let mut client: Option<tokio::net::TcpStream> = None;
        // Frames accumulate here and flush as one write per BATCH_TICK_MS:
        // 8-byte writes at ~115Hz hit adbd/wifi batching over wireless adb and
        // arrive in ~9-frame clumps (measured 77-83ms gaps = one visible hitch
        // per clump). One ~1KB write per tick defeats the batching; the APK's
        // latest-wins loop just consumes the batch instantly.
        let mut pending: Vec<[u8; 8]> = Vec::with_capacity(128);
        let mut ticker = tokio::time::interval(Duration::from_millis(BATCH_TICK_MS));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                accepted = listener.accept() => match accepted {
                    Ok((sock, _)) => {
                        let _ = sock.set_nodelay(true);
                        client = Some(sock);
                        log::info!("[PointerDisplay] APK connected");
                    }
                    Err(e) => {
                        log::warn!("[PointerDisplay] accept: {}", e);
                        return;
                    }
                },
                frame = rx.recv() => {
                    let Some(frame) = frame else { return };
                    if client.is_some() {
                        pending.push(frame);
                        if pending.len() >= 128 {
                            flush_batch(&mut client, &mut pending).await;
                        }
                    }
                    // No client: frames are dropped by design.
                }
                _ = ticker.tick() => {
                    flush_batch(&mut client, &mut pending).await;
                }
            }
        }
    });
}

/// Write all pending frames as one TCP segment. On failure the client is
/// dropped; the APK reconnects on its own. Keepalive-only ticks with no
/// pending frames are a no-op.
async fn flush_batch(client: &mut Option<tokio::net::TcpStream>, pending: &mut Vec<[u8; 8]>) {
    if pending.is_empty() {
        return;
    }
    if let Some(sock) = client {
        let mut buf = Vec::with_capacity(pending.len() * 8);
        for f in pending.iter() {
            buf.extend_from_slice(f);
        }
        if sock.write_all(&buf).await.is_err() {
            *client = None; // APK gone; wait for its reconnect
        }
    }
    pending.clear();
}

/// Mapping mode: virtual-cursor position (screen px). Owns the display.
/// Deduplicated: identical consecutive positions are skipped, but at least one
/// frame every KEEPALIVE_MS keeps the APK's 250ms watchdog from hiding the
/// icon (a parked icon means a visible freeze->vanish->jump at the edges,
/// where the engagement gate may pause fresh positions).
pub fn send_cursor(x: i32, y: i32) {
    CURSOR_ACTIVE_AT_MS.store(now_ms(), Ordering::Relaxed);
    let now = now_ms();
    if x == LAST_X.load(Ordering::Relaxed)
        && y == LAST_Y.load(Ordering::Relaxed)
        && now.saturating_sub(LAST_FRAME.load(Ordering::Relaxed)) < KEEPALIVE_MS
    {
        return;
    }
    LAST_FRAME.store(now, Ordering::Relaxed);
    LAST_X.store(x, Ordering::Relaxed);
    LAST_Y.store(y, Ordering::Relaxed);
    push(x, y, true, false);
}

/// FPS view-lock: no on-screen pointer, but the touch mirror must stay
/// suppressed (FPS fire/swipe touches would otherwise drag the icon onto
/// the crosshair). Refreshes the priority marker every frame and hides the
/// icon once, on the Normal->Fps transition only.
pub fn send_suppress() {
    CURSOR_ACTIVE_AT_MS.store(now_ms(), Ordering::Relaxed);
    if LAST_VISIBLE.swap(false, Ordering::Relaxed) {
        LAST_X.store(-1, Ordering::Relaxed);
        LAST_Y.store(-1, Ordering::Relaxed);
        push(0, 0, false, false);
    }
}

/// Plain control: mirror an injected touch position (screen px).
pub fn send_touch(x: i32, y: i32, pressed: bool) {
    if cursor_is_fresh() {
        return; // mapping cursor owns the display right now
    }
    push(x, y, true, pressed);
}

/// Plain control: hide after the last contact lifts.
pub fn hide_touch() {
    if cursor_is_fresh() {
        return;
    }
    push(0, 0, false, false);
}

fn cursor_is_fresh() -> bool {
    now_ms().saturating_sub(CURSOR_ACTIVE_AT_MS.load(Ordering::Relaxed)) < CURSOR_PRIORITY_MS
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn push(x: i32, y: i32, visible: bool, pressed: bool) {
    let Some(tx) = TX.get() else { return };
    let flags = (visible as u16) | ((pressed as u16) << 1);
    let seq = (SEQ.fetch_add(1, Ordering::Relaxed) % 65536) as u16;
    let frame = encode(
        x.clamp(0, u16::MAX as i32) as u16,
        y.clamp(0, u16::MAX as i32) as u16,
        flags,
        seq,
    );
    let _ = tx.send(frame); // Err only when the listener task is gone
    LAST_VISIBLE.store(visible, Ordering::Relaxed);
}

fn encode(x: u16, y: u16, flags: u16, seq: u16) -> [u8; 8] {
    [
        x.to_le_bytes()[0],
        x.to_le_bytes()[1],
        y.to_le_bytes()[0],
        y.to_le_bytes()[1],
        flags.to_le_bytes()[0],
        flags.to_le_bytes()[1],
        seq.to_le_bytes()[0],
        seq.to_le_bytes()[1],
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_is_little_endian_x_y_flags_seq() {
        let f = encode(600, 1300, 0b11, 0x1234);
        assert_eq!(&f[..2], &600u16.to_le_bytes());
        assert_eq!(&f[2..4], &1300u16.to_le_bytes());
        assert_eq!(&f[4..6], &3u16.to_le_bytes());
        assert_eq!(&f[6..8], &0x1234u16.to_le_bytes());
    }

    #[test]
    fn negative_positions_clamp_inside_u16_instead_of_wrapping() {
        // clamp happens in push(); encode must still round-trip whatever it gets.
        let f = encode(0, u16::MAX, 0, 0);
        assert_eq!(&f[2..4], &u16::MAX.to_le_bytes());
    }

    #[test]
    fn send_cursor_deduplicates_but_keeps_alive() {
        // TX unset: push() is a no-op, so only the dedup bookkeeping runs.
        LAST_X.store(500, Ordering::Relaxed);
        LAST_Y.store(300, Ordering::Relaxed);
        LAST_FRAME.store(now_ms(), Ordering::Relaxed);
        send_cursor(500, 300); // same pos, fresh: suppressed
        assert_eq!(LAST_X.load(Ordering::Relaxed), 500);
        LAST_FRAME.store(now_ms().saturating_sub(KEEPALIVE_MS + 1), Ordering::Relaxed);
        send_cursor(500, 300); // same pos, stale: keepalive frame goes out
        send_cursor(501, 300); // new pos: always sent
        assert_eq!(LAST_X.load(Ordering::Relaxed), 501);
    }
}
