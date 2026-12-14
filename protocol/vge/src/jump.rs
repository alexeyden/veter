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
    pub action_id: u32,
    pub regions: Vec<Rect>,
}

impl JumpTargets {
    pub fn write(&self, w: &mut Writer) {
        w.u32(self.revision);
        w.varu(self.targets.len() as u64);
        for target in &self.targets {
            w.u32(target.action_id);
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
        let mut ids = std::collections::HashSet::new();
        for _ in 0..count {
            let action_id = r.u32()?;
            let count = r.varu()?;
            if count == 0 || count > budget || !ids.insert(action_id) {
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
            targets.push(JumpTarget { action_id, regions });
        }
        Ok(Self { revision, targets })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JumpActivated {
    pub element_id: String,
    pub revision: u32,
    pub action_id: u32,
}

impl JumpActivated {
    pub fn envelope(&self) -> Vec<u8> {
        use crate::envelope::{append_frame, wrap_t2c_envelope};
        let mut body = Writer::new();
        body.str(&self.element_id);
        body.u32(self.revision);
        body.u32(self.action_id);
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
            action_id: r.u32().ok()?,
        };
        r.at_end().then_some(event)
    }
}
