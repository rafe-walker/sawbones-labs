//! Who is writing, on the engine path: the connection's user id, mapped by
//! the owner's own principal file, and nothing else.
//!
//! `mws-mcp` defaults to a principal the caller states in `_meta`
//! ([`mws_engine::principal::SelfAsserted`]). That must never reach a S.A.W.
//! client: a client could name itself after another principal and read its
//! plans, key and holds. [`SawPrincipals`] therefore ignores `_meta` entirely
//! and answers only for a connection whose peer user id the daemon read from
//! the socket (`SO_PEERCRED`, [`crate::peer::peer_uid`]) and found in the
//! owner's [`PrincipalMap`].

use mws_engine::principal::{Assurance, Principal, PrincipalSource};
use serde_json::{Map, Value};

use crate::daemon_config::PrincipalMap;

/// The session label every S.A.W. principal carries. The S.A.W. has no
/// session notion: a plan belongs to the principal, so the engine's
/// (agent, session) scope is the principal alone.
pub const SESSION: &str = "unit";

/// The text the daemon passes for a connection whose peer user id is `uid`.
#[must_use]
pub fn connection_id(uid: u32) -> String {
    format!("uid:{uid}")
}

/// The owner's map from peer user id to principal name, as the engine's
/// [`PrincipalSource`].
#[derive(Debug, Clone)]
pub struct SawPrincipals {
    map: PrincipalMap,
}

impl SawPrincipals {
    /// A source over the owner's principal map.
    #[must_use]
    pub fn new(map: PrincipalMap) -> Self {
        Self { map }
    }

    /// The principal of a peer user id, authenticated by the socket.
    #[must_use]
    pub fn of_uid(&self, uid: u32) -> Option<Principal> {
        let name = self.map.of_uid(uid)?;
        Some(Principal {
            agent: name.as_str().to_owned(),
            session: SESSION.to_owned(),
            assurance: Assurance::Authenticated,
        })
    }
}

impl PrincipalSource for SawPrincipals {
    /// `connection` must be exactly [`connection_id`] of a mapped user id.
    /// `meta` is never read: a principal a client states is never accepted.
    fn principal(&self, connection: Option<&str>, _meta: &Map<String, Value>) -> Option<Principal> {
        let text = connection?;
        let uid: u32 = text.strip_prefix("uid:")?.parse().ok()?;
        // Only the canonical spelling: no sign, no leading zero, no spaces.
        (connection_id(uid) == text).then_some(())?;
        self.of_uid(uid)
    }
}
