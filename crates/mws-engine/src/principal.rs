//! Who is writing (#538).
//!
//! Every write carries a [`Principal`]: the agent, the session label and how
//! sure the host is of both. The scopes differ on purpose:
//!
//! - plan ids and holds belong to the pair (agent, session);
//! - idempotency keys belong to the **agent** alone, so a retry from an agent
//!   that restarted and came back under a new session label still matches its
//!   first attempt and is never applied twice. The session is still recorded
//!   on the journal record and the receipt.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// How sure the host is of a principal's identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Assurance {
    /// The caller said who it is and nothing checked it.
    SelfAsserted,
    /// The transport authenticated the caller (a socket peer the host
    /// configured, a signed token, and so on).
    Authenticated,
}

/// The writer of a request.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Principal {
    /// The agent's stable name, such as `claude-main` or `claude-build-3`.
    pub agent: String,
    /// The session label, which changes when the agent restarts.
    pub session: String,
    /// How sure the host is of both.
    pub assurance: Assurance,
}

impl Principal {
    /// The scope of plan ids and holds: (agent, session).
    #[must_use]
    pub fn plan_scope(&self) -> (&str, &str) {
        (&self.agent, &self.session)
    }

    /// The scope of idempotency keys: the agent alone.
    #[must_use]
    pub fn idempotency_scope(&self) -> &str {
        &self.agent
    }
}

/// Where a request's [`Principal`] comes from. The host implements this per
/// transport: S.A.W. maps its socket peer to a configured agent name
/// ([`Assurance::Authenticated`]); [`SelfAsserted`] reads it from the request.
pub trait PrincipalSource {
    /// The principal for one request, given the transport's identity of the
    /// connection (if any) and the request's `_meta`. `None` refuses the
    /// request.
    fn principal(&self, connection: Option<&str>, meta: &Map<String, Value>) -> Option<Principal>;
}

/// The `_meta` key a self-asserted principal is read from:
/// `{"agent": "...", "session": "..."}`.
pub const PRINCIPAL_META_KEY: &str = "io.mws/principal";

/// Takes the agent and session the caller states in `_meta`, unchecked.
#[derive(Debug, Clone, Copy, Default)]
pub struct SelfAsserted;

impl PrincipalSource for SelfAsserted {
    fn principal(&self, _connection: Option<&str>, meta: &Map<String, Value>) -> Option<Principal> {
        let p = meta.get(PRINCIPAL_META_KEY)?.as_object()?;
        let field = |k: &str| {
            p.get(k)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty() && s.len() <= 128)
                .map(str::to_owned)
        };
        Some(Principal {
            agent: field("agent")?,
            session: field("session")?,
            assurance: Assurance::SelfAsserted,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idempotency_scope_ignores_the_session() {
        let a = Principal {
            agent: "claude-main".into(),
            session: "s1".into(),
            assurance: Assurance::SelfAsserted,
        };
        let b = Principal {
            session: "s2".into(),
            ..a.clone()
        };
        assert_eq!(a.idempotency_scope(), b.idempotency_scope());
        assert_ne!(a.plan_scope(), b.plan_scope());
    }
}
