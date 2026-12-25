//! Which of a project's VMs one is, and the ids they run under.
//!
//! **Decide by an exhaustive `match`**, never by `== VmRole::Db` or "everything else is the app":
//! a new role must stop the build at each decision (disk, wake and sleep, network fence, teardown,
//! re-adoption, metering), not fall through to the app's answer. What has to cover *every* VM of a
//! project loops over [`VmRole::ALL`].

use serde::{Deserialize, Serialize};

/// One list makes the enum, [`VmRole::ALL`] and the id suffixes, so a role can't be in one and
/// missing from another.
macro_rules! vm_roles {
    ($($(#[$meta:meta])* $role:ident = $suffix:literal,)+) => {
        /// Which of a project's Firecrackers this is.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum VmRole {
            $($(#[$meta])* $role,)+
        }

        impl VmRole {
            /// Every role, the app first.
            pub const ALL: &[VmRole] = &[$(VmRole::$role,)+];

            /// What follows the project id in the id of a VM of this role. `.` is legal in
            /// data-disk and lease ids (`[A-Za-z0-9._-]`) but **forbidden** in a project id
            /// (`[a-z0-9-]`), so no tenant can name a project like another's VM.
            const fn suffix(self) -> &'static str {
                match self {
                    $(VmRole::$role => $suffix,)+
                }
            }
        }
    };
}

vm_roles! {
    /// The tenant's application VM (server / site / functions). **The default**: a `handoff.json`
    /// from before roles has none and means this one.
    #[default]
    App = "",
    /// The sibling database VM (rhypedb only), present only for `tier = "dedicated"` projects.
    Db = ".db",
    /// The sibling mail VM (Stalwart only), for projects with managed mailboxes. Needs neither an
    /// app nor a database; no deploy touches it.
    Mail = ".mail",
}

impl VmRole {
    /// Whether a VM of this role is metered on a usage row of its own, keyed by its [`vm_id`],
    /// which the project's usage adds up. The app VM's row is the project's. Bytes on disk are
    /// always on the project's row ([`crate::storage`]).
    pub fn has_own_usage_row(self) -> bool {
        match self {
            VmRole::App => false,
            VmRole::Db | VmRole::Mail => true,
        }
    }
}

/// The id of a project's VM of `role`: the bare `project_id` for the app, else with the role's
/// suffix (`"{project_id}.db"`).
pub fn vm_id(project_id: &str, role: VmRole) -> String {
    format!("{project_id}{}", role.suffix())
}

/// Inverse of [`vm_id`]: `(project id, role)`. An id with no known suffix is an app VM's, whose id
/// IS the project's. A project named `foo-db` ends in `-db`, not `.db`, so it is never mis-parsed.
pub fn split_vm_id(id: &str) -> (&str, VmRole) {
    for role in VmRole::ALL {
        if !role.suffix().is_empty()
            && let Some(base) = id.strip_suffix(role.suffix())
        {
            return (base, *role);
        }
    }
    (id, VmRole::App)
}

/// The project a VM id belongs to: the store, deployment and quota key.
pub fn base_project_id(id: &str) -> &str {
    split_vm_id(id).0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_renders_to_the_bare_id_db_is_suffixed() {
        assert_eq!(vm_id("foo", VmRole::App), "foo");
        assert_eq!(vm_id("foo", VmRole::Db), "foo.db");
        // A hyphenated slug that merely *looks* db-ish stays intact.
        assert_eq!(vm_id("foo-db", VmRole::App), "foo-db");
        assert_eq!(vm_id("foo-db", VmRole::Db), "foo-db.db");
    }

    #[test]
    fn split_is_the_inverse_of_render() {
        for base in ["foo", "a", "my-app", "foo-db", "x1-2-3"] {
            for role in VmRole::ALL {
                assert_eq!(split_vm_id(&vm_id(base, *role)), (base, *role));
            }
        }
        assert_eq!(split_vm_id("foo-db"), ("foo-db", VmRole::App));
        assert_eq!(base_project_id("foo.db"), "foo");
        assert_eq!(base_project_id("foo"), "foo");
    }

    /// No role's id can be a project's, or another role's of any project.
    #[test]
    fn suffixes_are_apart_and_outside_the_project_id_alphabet() {
        for (i, role) in VmRole::ALL.iter().enumerate() {
            match role {
                VmRole::App => assert_eq!(role.suffix(), ""),
                VmRole::Db | VmRole::Mail => assert!(role.suffix().starts_with('.')),
            }
            for other in &VmRole::ALL[i + 1..] {
                assert_ne!(role.suffix(), other.suffix());
            }
        }
    }

    /// Handoff records carry the role by these names, across releases.
    #[test]
    fn role_names_in_records_are_fixed() {
        assert_eq!(VmRole::default(), VmRole::App);
        for (role, name) in [
            (VmRole::App, "\"app\""),
            (VmRole::Db, "\"db\""),
            (VmRole::Mail, "\"mail\""),
        ] {
            assert_eq!(serde_json::to_string(&role).unwrap(), name);
            assert_eq!(serde_json::from_str::<VmRole>(name).unwrap(), role);
        }
    }
}
