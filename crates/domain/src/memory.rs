use crate::identity::MemoryId;
use chrono::{DateTime, Utc};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layer {
    Experience,
    Atom,
    Scene,
    Profile,
    Work,
}

impl Layer {
    pub fn name(self) -> &'static str {
        match self {
            Self::Experience => "experience",
            Self::Atom => "atom",
            Self::Scene => "scene",
            Self::Profile => "profile",
            Self::Work => "work",
        }
    }

    pub fn source(self) -> Option<Self> {
        match self {
            Self::Atom => Some(Self::Experience),
            Self::Scene => Some(Self::Atom),
            Self::Profile => Some(Self::Scene),
            Self::Experience | Self::Work => None,
        }
    }
}

#[derive(Debug)]
pub struct Memory {
    pub id: MemoryId,
    pub layer: Layer,
    pub key: String,
    pub content: String,
    pub sources: Vec<MemoryId>,
    pub version: i32,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy)]
pub enum Retire {
    Archive,
    Forget,
}
