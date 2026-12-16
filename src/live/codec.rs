// SPDX-License-Identifier: GPL-3.0-or-later
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Family {
    Nordic52,
    Nordic54,
    Nearlink,
    Holtek,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reading {
    pub percent: i32,
    pub voltage_raw: Option<i32>,
    pub link_byte: i32,
    pub status_byte: Option<i32>,
}
impl Reading {
    pub fn voltage(&self) -> Option<i32> {
        self.voltage_raw.filter(|v| (2500..=4500).contains(v))
    }
}
fn checksum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0u8, |a, &b| a.wrapping_add(b))
}
impl Family {
    pub fn known(name: &str) -> Option<Self> {
        Some(match name {
            "nordic52" => Self::Nordic52,
            "nordic54" => Self::Nordic54,
            "evision_nearlink" => Self::Nearlink,
            "holtek_nano8k" => Self::Holtek,
            _ => return None,
        })
    }
    pub fn feature(self) -> bool {
        self == Self::Holtek
    }
    pub fn reply_len(self) -> usize {
        match self {
            Self::Nordic52 => 17,
            Self::Holtek => 65,
            _ => 64,
        }
    }
    pub fn request(self, wired: bool) -> Vec<u8> {
        match self {
            Self::Nordic52 => {
                let mut packet = vec![0; 17];
                packet[..2].copy_from_slice(&[8, 4]);
                packet[16] = 0x49;
                packet
            }
            Self::Nordic54 => {
                let mut packet = vec![0; 64];
                packet[0] = 8;
                packet[2..8].copy_from_slice(&[0x72, 2, 0, u8::from(!wired), 7, 1]);
                packet[1] = checksum(&packet[2..]);
                packet
            }
            Self::Nearlink => {
                let mut packet = vec![0; 64];
                packet[..4].copy_from_slice(&[if wired { 4 } else { 5 }, 1, 0, 0x1a]);
                packet
            }
            Self::Holtek => {
                let mut packet = vec![0; 9];
                packet[1] = 0x82;
                packet
            }
        }
    }
    pub fn identity_request(self, wired: bool) -> Option<Vec<u8>> {
        match self {
            Self::Nordic52 => {
                let mut packet = vec![0; 17];
                packet[..2].copy_from_slice(&[8, 0x10]);
                packet[16] = 0x3d;
                Some(packet)
            }
            Self::Nordic54 => {
                let mut packet = vec![0; 64];
                packet[0] = 8;
                packet[2..9].copy_from_slice(&[0x72, 8, 0, u8::from(!wired), 0x4a, 6, 0]);
                packet[1] = checksum(&packet[2..]);
                Some(packet)
            }
            _ => None,
        }
    }

    pub fn parse_identity(self, data: &[u8]) -> Option<(u32, u32)> {
        let (cid, mid) = match self {
            Self::Nordic52
                if data.len() == 17 && data[..3] == [8, 0x10, 0] && checksum(data) == 0x55 =>
            {
                (u32::from(data[6]), u32::from(data[7]))
            }
            Self::Nordic54
                if data.len() >= 13
                    && data[0] == 8
                    && data[1] != 0x73
                    && data[2] == 0
                    && data[5] == 0x4a
                    && usize::from(data[6]) >= 6
                    && usize::from(data[6]) <= data.len() - 7 =>
            {
                (
                    u32::from(data[8]),
                    u32::from_le_bytes(data[9..13].try_into().ok()?),
                )
            }
            _ => return None,
        };
        (cid != 0 || mid != 0).then_some((cid, mid))
    }

    pub fn accepts(self, data: &[u8], wired: bool) -> bool {
        match self {
            Self::Nordic52 => !(data.len() == 17 && data[0] == 8 && matches!(data[1], 0x0a | 0x10)),
            Self::Nordic54 => {
                !(data.len() >= 6
                    && data[0] == 8
                    && (data[1] == 0x73
                        || data[2] == 2
                        || matches!(data[5], 0 | 0x0f | 0x4a | 0x89)))
            }
            Self::Nearlink => {
                !(data.len() >= 4
                    && data[0] == (if wired { 4 } else { 5 })
                    && !matches!(data[3], 0x1a | 0xff))
            }
            Self::Holtek => data.len() == 64 && data[0] == 0x82,
        }
    }
    pub fn parse(self, data: &[u8], wired: bool) -> Result<Reading, &'static str> {
        let (percent, raw, link, status) = match self {
            Self::Nordic52 => {
                if data.len() != 17 {
                    return Err("invalid_length");
                }
                if data[0] != 8 {
                    return Err("invalid_report_id");
                }
                if data[1] != 4 {
                    return Err("invalid_command");
                }
                if checksum(data) != 0x55 {
                    return Err("invalid_checksum");
                }
                (
                    data[6],
                    Some(i32::from(u16::from_be_bytes([data[8], data[9]]))),
                    data[7],
                    Some(data[5]),
                )
            }
            Self::Nordic54 => {
                if data.len() < 8 {
                    return Err("invalid_length");
                }
                if data[0] != 8 {
                    return Err("invalid_report_id");
                }
                if data[1] == 0x73 || data[5] != 7 {
                    return Err("invalid_command");
                }
                if data[2] != 0 {
                    return Err("device_asleep");
                }
                if data[6] == 0 || usize::from(data[6]) > data.len() - 7 {
                    return Err("invalid_length");
                }
                if data[7] == 0 {
                    return Err("device_asleep");
                }
                (data[7], None, u8::from(wired), Some(data[2]))
            }
            Self::Nearlink => {
                if data.len() < 64 {
                    return Err("invalid_length");
                }
                if data[0] != (if wired { 4 } else { 5 }) {
                    return Err("invalid_report_id");
                }
                if data[3] == 0xff {
                    return Err("device_asleep");
                }
                if data[3] != 0x1a {
                    return Err("invalid_command");
                }
                (data[8], None, data[9], Some(data[3]))
            }
            Self::Holtek => {
                if !self.accepts(data, wired) {
                    return Err("invalid_report");
                }
                if data[9] == 0 {
                    return Err("device_asleep");
                }
                let pct = data[8] & 0x7f;
                if pct == 0 {
                    return Err("invalid_percent");
                }
                (pct, None, data[9], None)
            }
        };
        if percent > 100 {
            return Err("invalid_percent");
        }
        Ok(Reading {
            percent: i32::from(percent),
            voltage_raw: raw,
            link_byte: i32::from(link),
            status_byte: status.map(i32::from),
        })
    }
}

#[cfg(test)]
pub fn compx_frame(percent: u8, mv: u16, link: u8) -> Vec<u8> {
    let mut packet = vec![0; 17];
    packet[..2].copy_from_slice(&[8, 4]);
    packet[6] = percent;
    packet[7] = link;
    packet[8..10].copy_from_slice(&mv.to_be_bytes());
    packet[16] = 0x55u8.wrapping_sub(checksum(&packet));
    packet
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nordic52_preserves_packet_and_voltage_validation() {
        let good = compx_frame(70, 4081, 1);
        assert_eq!(
            Family::Nordic52.parse(&good, true).unwrap().voltage(),
            Some(4081)
        );
        assert_eq!(
            Family::Nordic52.parse(&good[..16], true),
            Err("invalid_length")
        );
        let mut corrupt = good;
        corrupt[6] = 96;
        assert_eq!(
            Family::Nordic52.parse(&corrupt, true),
            Err("invalid_checksum")
        );
        assert_eq!(
            Family::Nordic52
                .parse(&compx_frame(80, 5000, 0), false)
                .unwrap()
                .voltage(),
            None
        );
        assert_eq!(
            Family::Nordic52.parse(&compx_frame(101, 4000, 0), false),
            Err("invalid_percent")
        );
    }
    #[test]
    fn non_f1_battery_report_guards() {
        let mut reply = vec![0; 64];
        reply[0] = 0x82;
        reply[8] = 0x80 | 67;
        reply[9] = 1;
        assert_eq!(Family::Holtek.parse(&reply, false).unwrap().percent, 67);
        assert_eq!(
            Family::Holtek.parse(&reply[..63], false),
            Err("invalid_report")
        );
        reply[9] = 0;
        assert_eq!(Family::Holtek.parse(&reply, false), Err("device_asleep"));
        reply[0] = 8;
        reply[5] = 7;
        reply[6] = 1;
        reply[7] = 60;
        assert_eq!(Family::Nordic54.parse(&reply, true).unwrap().percent, 60);
        reply[2] = 2;
        assert!(!Family::Nordic54.accepts(&reply, true));
        reply[0] = 5;
        reply[3] = 0x1a;
        reply[8] = 85;
        assert_eq!(Family::Nearlink.parse(&reply, false).unwrap().percent, 85);
        reply[3] = 0xff;
        assert_eq!(Family::Nearlink.parse(&reply, false), Err("device_asleep"));
    }
}
