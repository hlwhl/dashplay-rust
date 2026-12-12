use plist::{Dictionary, Value};
use serde::{Deserialize, Serialize};

pub const TOUCH_HID_UID: u32 = 0x2a2a2a2a;
pub const KNOB_HID_UID: u32 = 0x2a2a2a2b;
pub const MEDIA_HID_UID: u32 = 0x2a2a2a2c;
pub const TELEPHONY_HID_UID: u32 = 0x2a2a2a2d;

const TOUCH_CONTACTS: usize = 2;
const BYTES_PER_FINGER: usize = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TouchPhase {
    Down,
    Move,
    Up,
    Cancel,
}

/// Normalized pointer/touch event sent from browser canvas (`0.0..=1.0`).
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct TouchEvent {
    pub phase: TouchPhase,
    pub x_norm: f32,
    pub y_norm: f32,
    pub pointer_id: u8,
}

/// Normalized single finger slot in a multi-touch snapshot (`slot` is 0 or 1).
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct MultiTouchContact {
    pub slot: u8,
    pub x_norm: f32,
    pub y_norm: f32,
    pub down: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct TouchContact {
    pub slot: u8,
    pub x: f32,
    pub y: f32,
    pub down: bool,
}

/// Encodes up to 2 touch contacts (preserving stable slot IDs 0 and 1) into the 12-byte HID multitouch report.
pub fn encode_touch_report(contacts: &[TouchContact]) -> Vec<u8> {
    let mut report = vec![0u8; BYTES_PER_FINGER * TOUCH_CONTACTS];
    for slot in 0..TOUCH_CONTACTS {
        report[slot * BYTES_PER_FINGER] = slot as u8;
    }
    for (idx, c) in contacts.iter().take(TOUCH_CONTACTS).enumerate() {
        let slot = if (c.slot as usize) < TOUCH_CONTACTS {
            c.slot as usize
        } else {
            idx
        };
        let offset = slot * BYTES_PER_FINGER;
        report[offset] = slot as u8;
        report[offset + 1] = if c.down { 0x01 } else { 0x00 };
        let x = c.x.max(0.0).round() as u16;
        let y = c.y.max(0.0).round() as u16;
        report[offset + 2..offset + 4].copy_from_slice(&x.to_le_bytes());
        report[offset + 4..offset + 6].copy_from_slice(&y.to_le_bytes());
    }
    report
}

pub fn touch_hid_device(x_max: u32, y_max: u32, display_uuid: &str) -> Value {
    hid_device_entry(
        TOUCH_HID_UID,
        "DashPlay Touchscreen",
        multitouch_descriptor(x_max as u16, y_max as u16),
        display_uuid,
    )
}

pub fn knob_hid_device(display_uuid: &str) -> Value {
    hid_device_entry(
        KNOB_HID_UID,
        "DashPlay Knob",
        KNOB_DESCRIPTOR.to_vec(),
        display_uuid,
    )
}

pub fn media_hid_device(display_uuid: &str) -> Value {
    hid_device_entry(
        MEDIA_HID_UID,
        "DashPlay Media",
        MEDIA_DESCRIPTOR.to_vec(),
        display_uuid,
    )
}

pub fn telephony_hid_device(display_uuid: &str) -> Value {
    hid_device_entry(
        TELEPHONY_HID_UID,
        "DashPlay Telephony",
        TELEPHONY_DESCRIPTOR.to_vec(),
        display_uuid,
    )
}

fn hid_device_entry(uid: u32, name: &str, descriptor: Vec<u8>, display_uuid: &str) -> Value {
    let mut dict = Dictionary::new();
    dict.insert("hidProductID".into(), Value::Integer(1.into()));
    dict.insert("hidVendorID".into(), Value::Integer(2.into()));
    dict.insert("hidCountryCode".into(), Value::Integer(0.into()));
    dict.insert("uuid".into(), Value::String(format!("{uid:x}")));
    dict.insert("name".into(), Value::String(name.into()));
    dict.insert("displayUUID".into(), Value::String(display_uuid.into()));
    dict.insert("hidDescriptor".into(), Value::Data(descriptor));
    Value::Dictionary(dict)
}

fn multitouch_descriptor(x_max: u16, y_max: u16) -> Vec<u8> {
    let mut out = vec![0x05, 0x0d, 0x09, 0x04, 0xa1, 0x01];
    for _ in 0..TOUCH_CONTACTS {
        out.extend_from_slice(&[
            0x05,
            0x0d,
            0x09,
            0x22,
            0xa1,
            0x02,
            0x09,
            0x38,
            0x75,
            0x08,
            0x95,
            0x01,
            0x81,
            0x02,
            0x15,
            0x00,
            0x25,
            0x01,
            0x09,
            0x33,
            0x75,
            0x01,
            0x95,
            0x01,
            0x81,
            0x02,
            0x95,
            0x07,
            0x81,
            0x03,
            0x05,
            0x01,
            0x26,
            (x_max & 0xff) as u8,
            ((x_max >> 8) & 0xff) as u8,
            0x09,
            0x30,
            0x75,
            0x10,
            0x95,
            0x01,
            0x81,
            0x02,
            0x26,
            (y_max & 0xff) as u8,
            ((y_max >> 8) & 0xff) as u8,
            0x09,
            0x31,
            0x81,
            0x02,
            0xc0,
        ]);
    }
    out.push(0xc0);
    out
}

const KNOB_DESCRIPTOR: &[u8] = &[
    0x05, 0x01, 0x09, 0x08, 0xa1, 0x01, 0x05, 0x09, 0x09, 0x01, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01,
    0x95, 0x01, 0x81, 0x02, 0x05, 0x0c, 0x0a, 0x23, 0x02, 0x0a, 0x24, 0x02, 0x95, 0x02, 0x81, 0x02,
    0x95, 0x05, 0x81, 0x01, 0x05, 0x01, 0x09, 0x01, 0xa1, 0x00, 0x09, 0x30, 0x09, 0x31, 0x15, 0x81,
    0x25, 0x7f, 0x75, 0x08, 0x95, 0x02, 0x81, 0x02, 0xc0, 0x09, 0x38, 0x15, 0x81, 0x25, 0x7f, 0x75,
    0x08, 0x95, 0x01, 0x81, 0x06, 0xc0,
];

const MEDIA_DESCRIPTOR: &[u8] = &[
    0x05, 0x0c, 0x09, 0x01, 0xa1, 0x01, 0x15, 0x00, 0x25, 0x06, 0x05, 0x0c, 0x0a, 0x00, 0x00, 0x0a,
    0xb0, 0x00, 0x0a, 0xb1, 0x00, 0x0a, 0xcd, 0x00, 0x0a, 0xb5, 0x00, 0x0a, 0xb6, 0x00, 0x0a, 0x9e,
    0x02, 0x75, 0x08, 0x95, 0x01, 0x81, 0x00, 0xc0,
];

const TELEPHONY_DESCRIPTOR: &[u8] = &[
    0x05, 0x0b, 0x09, 0x07, 0xa1, 0x01, 0x15, 0x00, 0x25, 0x11, 0x05, 0x0b, 0x09, 0x00, 0x09, 0x20,
    0x09, 0x21, 0x09, 0x26, 0x09, 0x2f, 0x09, 0xb0, 0x09, 0xb1, 0x09, 0xb2, 0x09, 0xb3, 0x09, 0xb4,
    0x09, 0xb5, 0x09, 0xb6, 0x09, 0xb7, 0x09, 0xb8, 0x09, 0xb9, 0x09, 0xba, 0x09, 0xbb, 0x05, 0x07,
    0x09, 0x2a, 0x75, 0x08, 0x95, 0x01, 0x81, 0x00, 0xc0,
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_two_finger_multitouch_preserving_stable_slots() {
        let rep = encode_touch_report(&[
            TouchContact { slot: 1, x: 640.0, y: 360.0, down: true },
            TouchContact { slot: 0, x: 200.0, y: 150.0, down: false },
        ]);
        assert_eq!(rep.len(), 12);
        // Slot 0
        assert_eq!(rep[0], 0);
        assert_eq!(rep[1], 0);
        assert_eq!(u16::from_le_bytes([rep[2], rep[3]]), 200);
        assert_eq!(u16::from_le_bytes([rep[4], rep[5]]), 150);
        // Slot 1
        assert_eq!(rep[6], 1);
        assert_eq!(rep[7], 1);
        assert_eq!(u16::from_le_bytes([rep[8], rep[9]]), 640);
        assert_eq!(u16::from_le_bytes([rep[10], rep[11]]), 360);
    }
}
