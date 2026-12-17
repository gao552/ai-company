use crate::{identity::DocumentId, DepartmentId, PositionId};

/// Every specified restriction must match the reader's current assignment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Audience {
    Company,
    Department(DepartmentId),
    Position(PositionId),
    Assignment(DepartmentId, PositionId),
}

#[derive(Debug)]
pub struct DocumentHeader {
    pub id: DocumentId,
    pub title: String,
    pub version: i32,
    pub audience: Audience,
}

#[derive(Debug)]
pub struct Document {
    pub header: DocumentHeader,
    pub content: String,
}
