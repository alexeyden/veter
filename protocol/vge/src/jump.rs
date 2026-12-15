//! Element-local jump targets and semantic activation events.

use crate::codec::{DecodeError, Reader, Rect, Writer};

pub const MAX_JUMP_REGIONS: u32 = 4096;
pub const JUMP_ACTIVATED: u8 = 0x06;

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct JumpTargets {
    pub revision: u32,
    pub targets: Vec<JumpTarget>,
}

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct JumpTarget {
    pub url: String,
    pub regions: Vec<Rect>,
}

pub fn valid_url(value: &str) -> bool {
    let Some((scheme, rest)) = value.split_once(':') else {
        return false;
    };
    value.len() <= 8192
        && !rest.is_empty()
        && scheme
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
        && scheme
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'-' | b'.'))
        && !value.chars().any(|c| c.is_control() || c.is_whitespace())
}

pub fn web_url(value: &str) -> bool {
    valid_url(value)
        && value.split_once("://").is_some_and(|(scheme, rest)| {
            (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
                && !rest.is_empty()
        })
}

impl JumpTargets {
    pub fn write(&self, w: &mut Writer) {
        w.u32(self.revision);
        w.varu(self.targets.len() as u64);
        for target in &self.targets {
            w.str(&target.url);
            w.varu(target.regions.len() as u64);
            for rect in &target.regions {
                for value in [rect.x, rect.y, rect.w, rect.h] {
                    w.f32(value);
                }
            }
        }
    }

    pub fn read(r: &mut Reader<'_>) -> Result<Self, DecodeError> {
        let revision = r.u32()?;
        let count = r.varu()?;
        let bad = DecodeError::bad_payload;
        let mut budget = u64::from(MAX_JUMP_REGIONS);
        if count > budget {
            return Err(bad());
        }
        let mut targets = Vec::new();
        for _ in 0..count {
            let url = r.string()?;
            if !valid_url(url) {
                return Err(bad());
            }
            let count = r.varu()?;
            if count == 0 || count > budget {
                return Err(bad());
            }
            budget -= count;
            let mut regions = Vec::new();
            for _ in 0..count {
                let rect = r.rect()?;
                if ![rect.x, rect.y, rect.w, rect.h]
                    .into_iter()
                    .all(f32::is_finite)
                    || rect.w <= 0.0
                    || rect.h <= 0.0
                {
                    return Err(bad());
                }
                regions.push(rect);
            }
            targets.push(JumpTarget {
                url: url.into(),
                regions,
            });
        }
        Ok(Self { revision, targets })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ActivationMode {
    Default,
    Context,
}

#[derive(Clone, Debug, PartialEq)]
pub struct JumpActivated {
    pub element_id: String,
    pub revision: u32,
    pub url: String,
    pub mode: ActivationMode,
    pub position: crate::codec::Point,
}

impl JumpActivated {
    pub fn envelope(&self) -> Vec<u8> {
        use crate::envelope::{append_frame, wrap_t2c_envelope};
        let mut body = Writer::new();
        body.str(&self.element_id);
        body.u32(self.revision);
        body.str(&self.url);
        body.u8(self.mode as u8);
        body.f32(self.position.x);
        body.f32(self.position.y);
        let mut frames = Vec::new();
        append_frame(&mut frames, JUMP_ACTIVATED, 0, &body.buf);
        wrap_t2c_envelope(&frames)
    }

    pub fn from_payload(payload: &[u8]) -> Option<Self> {
        let mut r = Reader::new(payload);
        if r.u8().ok()? != crate::frame::PROTOCOL_VERSION
            || r.u32().ok()? as usize != r.remaining()
            || r.u8().ok()? != JUMP_ACTIVATED
            || r.u32().ok()? != 0
            || r.u32().ok()? as usize != r.remaining()
        {
            return None;
        }
        let event = Self {
            element_id: r.string().ok()?.to_owned(),
            revision: r.u32().ok()?,
            url: r.string().ok()?.into(),
            mode: match r.u8().ok()? {
                0 => ActivationMode::Default,
                1 => ActivationMode::Context,
                _ => return None,
            },
            position: r.point().ok()?,
        };
        (r.at_end()
            && valid_url(&event.url)
            && event.position.x.is_finite()
            && event.position.y.is_finite())
        .then_some(event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn url_roundtrip() {
        for url in ["paper://file/17", "https://example.test/a?b=c"] {
            let mut jumps = JumpTargets {
                revision: 4,
                targets: vec![JumpTarget {
                    url: url.into(),
                    regions: vec![Rect {
                        x: 0.,
                        y: 1.,
                        w: 2.,
                        h: 3.,
                    }],
                }],
            };
            let mut w = Writer::new();
            jumps.write(&mut w);
            assert_eq!(JumpTargets::read(&mut Reader::new(&w.buf)).unwrap(), jumps);
            jumps.targets[0].url = "no scheme".into();
            let mut w = Writer::new();
            jumps.write(&mut w);
            assert!(JumpTargets::read(&mut Reader::new(&w.buf)).is_err());
        }
        assert!(!web_url("file:///tmp/file"));
        assert!(!valid_url("a:b\n"));
        assert!(web_url("HTTPS://example.test"));
    }
}
