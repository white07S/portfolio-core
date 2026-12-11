use ids::PrincipalTag;
use risk_engine::RiskScope;

/// What a principal may do within its scopes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    ApproveOrder,
    Activate,
    ReleaseHold,
    HaltCancel,
}

/// What an operator's command asks of its principal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequiredRole {
    HaltCancel,
    ReleaseHold,
    ReleaseHoldOrHaltCancel,
}

impl RequiredRole {
    /// The roles of which one is enough.
    pub(crate) fn any_of(self) -> &'static [Role] {
        match self {
            Self::HaltCancel => &[Role::HaltCancel],
            Self::ReleaseHold => &[Role::ReleaseHold],
            Self::ReleaseHoldOrHaltCancel => &[Role::ReleaseHold, Role::HaltCancel],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal {
    pub tag: PrincipalTag,
    /// A node scope covers every scope; any other covers itself only.
    pub scopes: Vec<RiskScope>,
    pub roles: Vec<Role>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidPrincipals {
    #[error("controls.principals repeats principal {}", .tag.0)]
    Duplicate { tag: PrincipalTag },
    #[error("principal {} has no scopes or no roles", .tag.0)]
    Empty { tag: PrincipalTag },
    #[error("no principal may release a hold at node scope: a halted start could not be recovered")]
    NoRecoveryAuthority,
}

/// The authenticated principals and their rights. There is no unauthenticated fallback: a tag
/// that is not here may do nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principals {
    list: Vec<Principal>,
}

impl Principals {
    /// # Errors
    /// A repeated tag, a principal without scopes or roles, or no principal who may release a
    /// hold at node scope.
    pub fn new(list: Vec<Principal>) -> Result<Self, InvalidPrincipals> {
        for (at, principal) in list.iter().enumerate() {
            if list.iter().take(at).any(|other| other.tag == principal.tag) {
                return Err(InvalidPrincipals::Duplicate { tag: principal.tag });
            }
            if principal.scopes.is_empty() || principal.roles.is_empty() {
                return Err(InvalidPrincipals::Empty { tag: principal.tag });
            }
        }
        let principals = Self { list };
        if !principals.allows_anywhere_release() {
            return Err(InvalidPrincipals::NoRecoveryAuthority);
        }
        Ok(principals)
    }

    fn allows_anywhere_release(&self) -> bool {
        self.list.iter().any(|principal| {
            principal.roles.contains(&Role::ReleaseHold) && principal.scopes.contains(&RiskScope::Node)
        })
    }

    /// Whether `tag` holds `role` at `scope`.
    #[must_use]
    pub fn allows(&self, tag: PrincipalTag, role: Role, scope: RiskScope) -> bool {
        self.list.iter().any(|principal| {
            principal.tag == tag
                && principal.roles.contains(&role)
                && principal
                    .scopes
                    .iter()
                    .any(|held| *held == RiskScope::Node || *held == scope)
        })
    }
}
