//! What a new driver version asks for that the version it replaces did not
//! (`docs/driver-contract.md`, section 5): a write list, a command list, a
//! sysfs list or a set of links that grew. The reload report and the journal
//! name it, so the owner sees it when signing and does not only see a new
//! hash.
//!
//! Only checked names (`[a-z0-9_.]{1,32}`) are ever put in the words. A
//! command line or an attribute name is the manifest's own text, so it is
//! counted and never copied.

use sawbones_driver_protocol::Manifest;

/// What grew between two manifests of one driver.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Widening {
    /// Write frames the new manifest has and the old one did not.
    pub writes_added: Vec<String>,
    /// Write frames both have whose template, slots, effect class or setting
    /// differ.
    pub writes_changed: Vec<String>,
    /// Command lines the new manifest has and the old one did not.
    pub commands_added: usize,
    /// Sysfs attributes the new manifest has and the old one did not.
    pub sysfs_added: usize,
    /// Link kinds the new manifest needs and the old one did not.
    pub links_added: Vec<String>,
    /// The safety table the new manifest names, when it differs from the
    /// old one's: `Some(None)` when the new one names none. A checked name.
    pub safety_changed: Option<Option<String>>,
}

impl Widening {
    /// Whether anything grew or changed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.writes_added.is_empty()
            && self.writes_changed.is_empty()
            && self.commands_added == 0
            && self.sysfs_added == 0
            && self.links_added.is_empty()
            && self.safety_changed.is_none()
    }

    /// One short host-written phrase per kind of growth.
    #[must_use]
    pub fn words(&self) -> Vec<String> {
        let mut out = Vec::new();
        if !self.writes_added.is_empty() {
            out.push(format!(
                "new write frame(s): {}",
                self.writes_added.join(", ")
            ));
        }
        if !self.writes_changed.is_empty() {
            out.push(format!(
                "changed write frame(s): {}",
                self.writes_changed.join(", ")
            ));
        }
        if self.commands_added > 0 {
            out.push(format!("{} new command line(s)", self.commands_added));
        }
        if self.sysfs_added > 0 {
            out.push(format!("{} new sysfs attribute(s)", self.sysfs_added));
        }
        if !self.links_added.is_empty() {
            out.push(format!("new link kind(s): {}", self.links_added.join(", ")));
        }
        match &self.safety_changed {
            Some(Some(name)) => out.push(format!("safety table now {name}")),
            Some(None) => out.push("safety table removed".to_owned()),
            None => {}
        }
        out
    }
}

/// What `new` asks for beyond `old`.
#[must_use]
pub fn widening(old: &Manifest, new: &Manifest) -> Widening {
    let mut w = Widening::default();
    for write in &new.writes {
        match old.writes.iter().find(|o| o.name == write.name) {
            None => w.writes_added.push(write.name.clone()),
            Some(o) if o != write => w.writes_changed.push(write.name.clone()),
            Some(_) => {}
        }
    }
    w.commands_added = new
        .commands
        .iter()
        .filter(|c| !old.commands.contains(c))
        .count();
    w.sysfs_added = new.sysfs.iter().filter(|c| !old.sysfs.contains(c)).count();
    w.links_added = new
        .links
        .iter()
        .filter(|l| !old.links.contains(l))
        .map(|l| format!("{l:?}").to_ascii_lowercase())
        .collect();
    if old.safety != new.safety {
        w.safety_changed = Some(new.safety.clone());
    }
    w
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::simkit::SIM_MANIFEST;

    fn manifest() -> Manifest {
        Manifest::parse(SIM_MANIFEST.as_bytes()).unwrap()
    }

    #[test]
    fn the_same_manifest_widens_nothing() {
        assert!(widening(&manifest(), &manifest()).is_empty());
    }

    #[test]
    fn a_new_frame_command_and_link_are_named() {
        let old = manifest();
        let mut new = manifest();
        let mut frame = new.writes[0].clone();
        frame.name = "extra".to_owned();
        new.writes.push(frame);
        new.writes[1].effect = sawbones_instrument::ConfigEffect::InstrumentOnly;
        new.commands.push(sawbones_driver_protocol::CommandDecl {
            name: "stats".to_owned(),
            program: "ethtool".to_owned(),
            argv: vec!["-S".to_owned(), "eth0".to_owned()],
            slots: Vec::new(),
            fixed: Vec::new(),
            effect: sawbones_driver_protocol::CommandEffect::Query,
            max_stdout_bytes: 1024,
            deadline_ms: 1000,
        });
        new.links.push(sawbones_driver_protocol::LinkKind::Command);
        let w = widening(&old, &new);
        assert_eq!(w.writes_added, ["extra"]);
        assert_eq!(w.writes_changed, ["conf"]);
        assert_eq!(w.commands_added, 1);
        assert_eq!(w.links_added, ["command"]);
        let text = w.words().join("; ");
        assert!(
            text.contains("extra") && !text.contains("ethtool") && !text.contains("eth0"),
            "{text}"
        );
    }

    #[test]
    fn regression_534_safety_table_change_is_a_widening() {
        let old = manifest();
        let mut new = manifest();
        new.safety = Some("passive_net".to_owned());
        let w = widening(&old, &new);
        assert!(!w.is_empty());
        assert_eq!(w.safety_changed, Some(Some("passive_net".to_owned())));
        assert!(w
            .words()
            .join("; ")
            .contains("safety table now passive_net"));
        let back = widening(&new, &old);
        assert_eq!(back.safety_changed, Some(None));
        assert!(back.words().join("; ").contains("safety table removed"));
        assert!(widening(&new, &new).is_empty());
    }
}
