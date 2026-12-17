//! 领域身份类型。
//!
//! 每个实体使用独立的 ID newtype，避免把不同实体的 UUID 混用。

use std::fmt;
use std::str::FromStr;

use uuid::Uuid;

macro_rules! define_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(Uuid);

        impl $name {
            /// 生成一个新的随机 ID。
            pub fn generate() -> Self {
                Self(Uuid::new_v4())
            }

            /// 从已有 UUID 恢复 ID，用于数据库映射或外部输入。
            pub const fn from_uuid(value: Uuid) -> Self {
                Self(value)
            }

            /// 以 UUID 引用形式暴露内部值。
            pub const fn as_uuid(&self) -> &Uuid {
                &self.0
            }

            /// 取出内部 UUID。
            pub const fn into_uuid(self) -> Uuid {
                self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }

        impl FromStr for $name {
            type Err = uuid::Error;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Uuid::parse_str(value).map(Self)
            }
        }
    };
}

define_id!(
    /// 人类所有者身份。
    HumanId
);
define_id!(
    /// 公司自身的标识。
    CompanyId
);
define_id!(
    /// 员工的稳定身份，重新入职时保留。
    AgentId
);
define_id!(
    /// 公司内部门。
    DepartmentId
);
define_id!(
    /// 公司级岗位定义。
    PositionId
);
define_id!(
    /// 员工在某家公司的一次任职。
    EmploymentId
);

define_id!(ApprovalId);
define_id!(PolicyId);
define_id!(MemoryId);
define_id!(DocumentId);
define_id!(MessageId);
define_id!(TaskId);

#[cfg(test)]
mod tests {
    use super::*;

    macro_rules! assert_id_round_trip {
        ($id_type:ty) => {{
            let raw = Uuid::new_v4();
            let id = <$id_type>::from_uuid(raw);

            assert_eq!(id.as_uuid(), &raw);
            assert_eq!(id.into_uuid(), raw);
            assert_eq!(id.to_string(), raw.to_string());
            assert_eq!(<$id_type>::from_str(&id.to_string()).unwrap(), id);
        }};
    }

    #[test]
    fn all_ids_round_trip_through_uuid_text() {
        assert_id_round_trip!(HumanId);
        assert_id_round_trip!(CompanyId);
        assert_id_round_trip!(AgentId);
        assert_id_round_trip!(DepartmentId);
        assert_id_round_trip!(PositionId);
        assert_id_round_trip!(EmploymentId);
    }

    #[test]
    fn generated_ids_are_unique() {
        assert_ne!(AgentId::generate(), AgentId::generate());
    }
}
