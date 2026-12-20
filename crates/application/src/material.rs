//! Immutable originals, bounded previews and explicit meeting audiences.
use crate::employee::{EmployeeToolError as Error, Result};
use ai_company_domain::{task::Participant, EmploymentId};
use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

pub const MAX_FILES: usize = 8;
pub const MAX_IMAGES: usize = 12;
pub const MAX_ORIGINAL: usize = 64 * 1024 * 1024;
pub const MAX_TEXT: usize = 16_000;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Preview {
    pub label: String,
    pub jpeg: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Upload {
    pub name: String,
    pub kind: String,
    pub content: String,
    #[serde(default)]
    pub excerpt: String,
    #[serde(default)]
    pub previews: Vec<Preview>,
}

pub struct Material {
    pub name: String,
    pub kind: String,
    pub bytes: Vec<u8>,
    pub excerpt: String,
    pub previews: Vec<Preview>,
}

impl Upload {
    pub fn validate(self) -> Result<Material> {
        let clean = |s: &str, n| {
            !s.trim().is_empty() && s.chars().count() <= n && !s.chars().any(char::is_control)
        };
        if !clean(&self.name, 220)
            || self.name.contains(['/', '\\', ':'])
            || matches!(self.name.as_str(), "." | "..")
            || !matches!(
                self.kind.as_str(),
                "text" | "document" | "image" | "video" | "audio" | "file"
            )
            || self.excerpt.contains('\0')
            || self.excerpt.chars().count() > MAX_TEXT
            || self.previews.len() > MAX_IMAGES
            || (matches!(self.kind.as_str(), "image" | "video") && self.previews.is_empty())
            || (self.kind == "text" && self.excerpt.trim().is_empty())
        {
            return Err(Error::Invalid);
        }
        for image in &self.previews {
            if !clean(&image.label, 100) || image.jpeg.len() > 350_000 {
                return Err(Error::Invalid);
            }
            let bytes = STANDARD.decode(&image.jpeg).map_err(|_| Error::Invalid)?;
            let mut reader = image::ImageReader::with_format(
                std::io::Cursor::new(bytes),
                image::ImageFormat::Jpeg,
            );
            let mut limits = image::Limits::default();
            limits.max_image_width = Some(1280);
            limits.max_image_height = Some(1280);
            limits.max_alloc = Some(16 * 1024 * 1024);
            reader.limits(limits);
            reader.decode().map_err(|_| Error::Invalid)?;
        }
        let bytes = STANDARD.decode(self.content).map_err(|_| Error::Invalid)?;
        if bytes.is_empty() || bytes.len() > MAX_ORIGINAL {
            return Err(Error::Invalid);
        }
        Ok(Material {
            name: self.name,
            kind: self.kind,
            bytes,
            excerpt: self.excerpt,
            previews: self.previews,
        })
    }
}

pub fn valid_ids(ids: &[Uuid]) -> bool {
    ids.len() <= MAX_FILES
        && ids.iter().collect::<std::collections::HashSet<_>>().len() == ids.len()
}

#[async_trait]
pub trait MaterialStore: Send + Sync {
    async fn upload(&self, actor: Participant, upload: Upload) -> Result<Value>;
    async fn original(&self, actor: Participant, id: Uuid) -> Result<Vec<u8>>;
    async fn preview(&self, actor: Participant, id: Uuid) -> Result<Value>;
    async fn materials(&self, actor: Participant) -> Result<Value>;
    async fn attach(&self, host: EmploymentId, meeting: Uuid, ids: &[Uuid]) -> Result<()>;
}
