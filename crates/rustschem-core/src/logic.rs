// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]
//! Four-state values in declaration order, shared by simulation and plotting.
use crate::{SchemResult, v2::invalid};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Logic {
    Zero,
    One,
    X,
    Z,
}
impl Logic {
    pub fn decode(bit: u8) -> Option<Self> {
        match bit.to_ascii_uppercase() {
            b'0' => Some(Self::Zero),
            b'1' => Some(Self::One),
            b'X' => Some(Self::X),
            b'Z' => Some(Self::Z),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BusFormat {
    #[default]
    Hex,
    Signed,
    Unsigned,
    Binary,
}

impl BusFormat {
    /// Preserve X/Z in binary. Numeric modes never coerce uncertain lanes to zero.
    pub fn format(self, bits: &str) -> String {
        if bits.is_empty() || bits.bytes().any(|b| Logic::decode(b).is_none()) {
            return "X".into();
        }
        if bits.len() == 1 || self == Self::Binary {
            return bits.to_ascii_uppercase();
        }
        if bits.contains(['x', 'X']) {
            return "X".into();
        }
        if bits.contains(['z', 'Z']) {
            return "Z".into();
        }
        if self == Self::Hex {
            let digits: String = bits
                .as_bytes()
                .rchunks(4)
                .rev()
                .map(|nibble| {
                    let v = nibble.iter().fold(0, |v, b| v * 2 + (b - b'0'));
                    char::from(b"0123456789ABCDEF"[usize::from(v)])
                })
                .collect();
            return format!("0x{digits}");
        }
        // Decimal long multiplication works above 128 bits, including the minimum signed word.
        let neg = self == Self::Signed && bits.starts_with('1');
        let mut digits = vec![0u8];
        for b in bits.bytes() {
            let mut carry = (b - b'0') ^ u8::from(neg);
            for d in &mut digits {
                let v = *d * 2 + carry;
                *d = v % 10;
                carry = v / 10;
            }
            if carry > 0 {
                digits.push(carry)
            }
        }
        if neg {
            let mut carry = 1;
            for d in &mut digits {
                let v = *d + carry;
                *d = v % 10;
                carry = v / 10;
            }
            if carry > 0 {
                digits.push(carry)
            }
        }
        let mut s = if neg {
            String::from("-")
        } else {
            String::new()
        };
        s.extend(digits.iter().rev().map(|d| char::from(b'0' + d)));
        s
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DigitalTrace {
    pub name: String,
    pub width: usize,
    pub left: i64,
    pub right: i64,
    #[serde(default)]
    pub signed: bool,
    pub transitions: Vec<(u64, String)>,
}
impl DigitalTrace {
    pub fn validate(&self) -> SchemResult<()> {
        if !(1..=65535).contains(&self.width)
            || self.left.abs_diff(self.right) != self.width as u64 - 1
            || self.transitions.windows(2).any(|p| p[0].0 > p[1].0)
            || self.transitions.iter().any(|(_, s)| {
                s.len() != self.width || s.bytes().any(|b| Logic::decode(b).is_none())
            })
        {
            return Err(invalid(format!(
                "invalid logic range, value or transition order for {}",
                self.name
            )));
        }
        Ok(())
    }
    /// Right-continuous. The last delta at an equal timestamp wins.
    pub fn at_fs(&self, t: u64) -> Option<&str> {
        let i = self.transitions.partition_point(|(time, _)| *time <= t);
        Some(&self.transitions.get(i.checked_sub(1)?)?.1)
    }
    pub fn at(&self, t_s: f64) -> Option<&str> {
        if !t_s.is_finite() || t_s < 0.0 {
            return None;
        }
        let fs = t_s * 1e15;
        let rounded = fs.round();
        self.at_fs(if (fs - rounded).abs() <= 2.0 * f64::EPSILON * fs {
            rounded
        } else {
            fs
        } as u64)
    }
    pub fn formatted_at(&self, t_s: f64, format: BusFormat) -> String {
        format.format(self.at(t_s).unwrap_or("X"))
    }
    pub fn edges(&self, rising: Option<bool>) -> Vec<f64> {
        self.transitions
            .windows(2)
            .filter_map(|pair| {
                let up = match (pair[0].1.as_str(), pair[1].1.as_str()) {
                    ("0", "1") => true,
                    ("1", "0") => false,
                    _ => return None,
                };
                rising
                    .is_none_or(|r| r == up)
                    .then_some(pair[1].0 as f64 / 1e15)
            })
            .collect()
    }
}
