//! Maskrom boot-area transfer over the libusb backend.
//!
//! The nusb/usbfs URB path never completes vendor control OUT requests on some
//! RK3399 ROM builds, so areas 0x471/0x472 are written through libusb exactly
//! like the official `rkdeveloptool` does: 4096-byte vendor control transfers,
//! CRC-16/CCITT appended to the whole entry, plus the padding quirk the ROM
//! expects for 4094/4095-byte tails.

use std::time::Duration;

const REQUEST_TYPE: u8 = 0x40;
const REQUEST: u8 = 0x0c;
const BLOCK: usize = 4096;
/// The reference host tool passes `CMD_TIMEOUT = 0` (wait forever) to libusb.
/// The ROM verifies the entry CRC and starts the DDR blob while the final
/// transfer is pending, which can take far longer than a plain 4 KiB packet.
const TIMEOUT: Duration = Duration::from_secs(120);
const ROCKCHIP_VENDOR: u16 = 0x2207;

pub enum Outcome {
    /// The transfer completed.
    Done,
    /// libusb could not provide the device; the caller may use another backend.
    Unavailable(String),
    /// The device rejected the transfer.
    Failed(String),
}
/// Write one boot entry to a maskrom area, mirroring `RKU_DeviceRequest`.
pub fn write_area(identity: &str, area: u16, data: &[u8]) -> Outcome {
    let handle = match open(identity) {
        Ok(handle) => handle,
        Err(message) => return Outcome::Unavailable(message),
    };
    let (framed, pending) = frame(data);
    for (index, chunk) in framed.chunks(BLOCK).enumerate() {
        match handle.write_control(REQUEST_TYPE, REQUEST, 0, area, chunk, TIMEOUT) {
            Ok(written) if written == chunk.len() => {}
            Ok(written) => {
                return Outcome::Failed(format!(
                    "Maskrom area 0x{area:03x} block {index}: wrote {written} of {} bytes",
                    chunk.len()
                ))
            }
            Err(error) => {
                // Cancelling a vendor request leaves the ROM waiting on a
                // half-transferred entry; reset the port so the caller's retry
                // starts from a usable state instead of failing at block 0.
                let _ = handle.reset();
                return Outcome::Failed(format!(
                    "Maskrom area 0x{area:03x} block {index}: {error}"
                ));
            }
        }
    }
    if pending {
        // The ROM expects a trailing one-byte packet when the CRC lands exactly
        // on a block boundary; rkdeveloptool sends the same filler packet.
        if let Err(error) = handle.write_control(REQUEST_TYPE, REQUEST, 0, area, &[0u8], TIMEOUT) {
            return Outcome::Failed(format!("Maskrom area 0x{area:03x} tail packet: {error}"));
        }
    }
    Outcome::Done
}

/// Append the padding byte and the CRC exactly like the reference host tool.
fn frame(data: &[u8]) -> (Vec<u8>, bool) {
    let mut buffer = Vec::with_capacity(data.len() + 3);
    buffer.extend_from_slice(data);
    let mut pending = false;
    match buffer.len() % BLOCK {
        4095 => buffer.push(0),
        4094 => pending = true,
        _ => {}
    }
    let crc = crc16(&buffer);
    buffer.push((crc >> 8) as u8);
    buffer.push((crc & 0xff) as u8);
    (buffer, pending)
}

/// CRC-16/CCITT-FALSE: poly 0x1021, init 0xFFFF, no reflection, no final XOR.
fn crc16(data: &[u8]) -> u16 {
    let mut crc = 0xffffu16;
    for byte in data {
        crc ^= u16::from(*byte) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// Resolve `usb:<bus>:<port>[.<port>...]` to an open libusb handle.
fn open(identity: &str) -> Result<rusb::DeviceHandle<rusb::GlobalContext>, String> {
    let (bus, ports) = parse_identity(identity)
        .ok_or_else(|| format!("Unsupported device identity {identity}"))?;
    let devices =
        rusb::devices().map_err(|error| format!("Cannot enumerate USB devices: {error}"))?;
    for device in devices.iter() {
        let descriptor = match device.device_descriptor() {
            Ok(descriptor) => descriptor,
            Err(_) => continue,
        };
        if descriptor.vendor_id() != ROCKCHIP_VENDOR || device.bus_number() != bus {
            continue;
        }
        if !ports.is_empty() {
            match device.port_numbers() {
                Ok(chain) if chain == ports => {}
                _ => continue,
            }
        }
        return device
            .open()
            .map_err(|error| format!("Cannot open {identity}: {error}"));
    }
    Err(format!("No Rockchip device matches {identity}"))
}

fn parse_identity(identity: &str) -> Option<(u8, Vec<u8>)> {
    let rest = identity.strip_prefix("usb:")?;
    let (bus, ports) = rest.split_once(':')?;
    let bus = bus.parse().ok()?;
    if ports.starts_with("address-") {
        return Some((bus, Vec::new()));
    }
    let ports: Vec<u8> = ports
        .split('.')
        .map(str::parse)
        .collect::<Result<_, _>>()
        .ok()?;
    Some((bus, ports))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_matches_the_reference_polynomial() {
        assert_eq!(crc16(b"123456789"), 0x29b1);
        assert_eq!(crc16(&[]), 0xffff);
    }

    #[test]
    fn framing_matches_rkdeveloptool_rules() {
        let (framed, pending) = frame(&[1u8; 4096]);
        assert!(!pending);
        assert_eq!(framed.len(), 4098);
        let (framed, pending) = frame(&[1u8; 4095]);
        assert!(!pending);
        assert_eq!(framed.len(), 4098);
        assert_eq!(framed[4095], 0);
        let (framed, pending) = frame(&[1u8; 4094]);
        assert!(pending);
        assert_eq!(framed.len(), 4096);
        let (framed, pending) = frame(&[1u8; 10]);
        assert!(!pending);
        assert_eq!(framed.len(), 12);
        assert_eq!(framed[10], (crc16(&framed[..10]) >> 8) as u8);
        assert_eq!(framed[11], (crc16(&framed[..10]) & 0xff) as u8);
    }

    #[test]
    fn identities_parse_bus_and_port_chain() {
        assert_eq!(parse_identity("usb:3:9.1"), Some((3, vec![9, 1])));
        assert_eq!(parse_identity("usb:1:address-7"), Some((1, Vec::new())));
        assert_eq!(parse_identity("usb:3:9"), Some((3, vec![9])));
        assert_eq!(parse_identity("bus 3 device 9"), None);
    }
}
