use super::*;
use crate::keys::{KeyKind, new_key};

fn write(p: &Path, text: &str, mode: u32) {
    std::fs::write(p, text).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
}

const PAIR: &str = "# made up\nAWS_ACCESS_KEY_ID=AK\nAWS_SECRET_ACCESS_KEY=SK\n";

/// A directory holding everything a config names, and the config itself.
fn dir() -> (tempfile::TempDir, String) {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    write(&p.join("nightly"), PAIR, 0o600);
    write(&p.join("hourly"), PAIR, 0o600);
    new_key(KeyKind::Keeper, &p.join("identity")).unwrap();
    new_key(KeyKind::Signing, &p.join("signing")).unwrap();
    let at = p.display();
    let text = format!(
        "endpoint = \"https://s3.example\"\nregion = \"r\"\nbucket = \"nightly\"\n\
         credentials_file = \"{at}/nightly\"\nidentity_file = \"{at}/identity\"\n\
         signing_key_file = \"{at}/signing\"\nstate_dir = \"{at}/state\"\n\
         report_dir = \"{at}/state/reports\"\n[hourly]\nbucket = \"hourly\"\n\
         credentials_file = \"{at}/hourly\"\n"
    );
    (d, text)
}

fn load_text(d: &tempfile::TempDir, text: &str, mode: u32) -> Result<Setup> {
    let p = d.path().join("config.toml");
    write(&p, text, mode);
    load(&p)
}

fn why(r: Result<Setup>) -> String {
    format!("{:#}", r.err().expect("must be refused"))
}

/// Until the operator writes `deletion = true`, nothing may go.
#[test]
fn deletion_is_off_unless_turned_on() {
    let (d, text) = dir();
    let s = load_text(&d, &text, 0o640).unwrap();
    assert!(!s.deletion && s.hourly.is_some());
    let s = load_text(&d, &format!("deletion = true\n{text}"), 0o640).unwrap();
    assert!(s.deletion);
}

#[test]
fn unsafe_files_and_settings_are_refused() {
    let (d, text) = dir();
    assert!(why(load_text(&d, &text, 0o660)).contains("lets group"));
    let same = text.replace("bucket = \"hourly\"", "bucket = \"nightly\"");
    assert!(why(load_text(&d, &same, 0o600)).contains("another bucket"));
    let plain = text.replace("https://", "http://");
    assert!(why(load_text(&d, &plain, 0o600)).contains("not allowed"));
    assert!(load_text(&d, &format!("deletoin = true\n{text}"), 0o600).is_err());
    let odd = format!("discard_records = [\"o/1@v\"]\n{text}");
    assert!(why(load_text(&d, &odd, 0o600)).contains("isn't r/"));
    let store = jkbase_backup::names::CONTROL_STORE;
    let with = |name: &str| load_text(&d, &format!("discard_records = [{name:?}]\n{text}"), 0o600);
    with(&format!("{store}@v")).unwrap();
    assert!(with(&format!("{store}@")).is_err() && with(&format!("{store}2@v")).is_err());
    let none = format!("check_hours_per_day = 0\n{text}");
    assert!(why(load_text(&d, &none, 0o600)).contains("above 0"));
    for f in ["nightly", "hourly", "identity", "signing", "state"] {
        let p = d.path().join(f);
        let was = std::fs::metadata(&p).unwrap().permissions();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(load_text(&d, &text, 0o600).is_err(), "{f} readable by all");
        std::fs::set_permissions(&p, was).unwrap();
    }
    load_text(&d, &text, 0o600).unwrap();
}

#[test]
fn expected_names_are_exact_foreign_and_dated() {
    let (d, text) = dir();
    let with = |entries: &[(&str, &str)]| {
        let tables = entries.iter().map(|(name, until)| {
            format!("[[expected_names]]\nname = {name:?}\nuntil = {until:?}\n")
        });
        load_text(&d, &(text.clone() + &tables.collect::<String>()), 0o600)
    };
    let s = with(&[("setup-test/hello", "1970-01-02")]).unwrap();
    assert_eq!(s.expected["setup-test/hello"], 86_400);
    assert!(why(with(&[("", "2027-01-23")])).contains("empty"));
    let object = jkbase_backup::names::object(&jkbase_seal::ObjectId::random());
    let store = jkbase_backup::names::CONTROL_STORE;
    for ours in [object.as_str(), "r/x", "t/x", store] {
        assert!(
            why(with(&[(ours, "2027-01-23")])).contains("our own"),
            "{ours}"
        );
    }
    for day in ["", "soon", "2027-02-30", "2027-01-23T12:00:00Z"] {
        assert!(why(with(&[("a", day)])).contains("isn't a day"), "{day}");
    }
    let twice = [("a", "2027-01-23"), ("a", "2027-01-24")];
    assert!(why(with(&twice)).contains("twice"));
    let undated = format!("{text}[[expected_names]]\nname = \"a\"\n");
    assert!(why(load_text(&d, &undated, 0o600)).contains("until"));
}

/// More hours than a run has are cut, and the run goes on: locks can't wait for a person.
#[test]
fn too_many_hours_are_lowered() {
    let (d, text) = dir();
    for (asked, used) in [(16, 16), (17, 16), (20, 16), (i64::MAX, 16), (1, 1)] {
        let text = format!("check_hours_per_day = {asked}\n{text}");
        let s = load_text(&d, &text, 0o600).unwrap();
        assert_eq!(s.check_secs, used * 3600, "{asked}");
    }
}

#[test]
fn a_credentials_error_never_shows_the_secret() {
    let (d, text) = dir();
    for bad in ["AWS_SECRET_ACCESS_KEY=hunter2 x\n", "hunter2\n", ""] {
        write(&d.path().join("nightly"), bad, 0o600);
        assert!(!why(load_text(&d, &text, 0o600)).contains("hunter2"));
    }
}

#[test]
fn one_run_at_a_time() {
    let d = tempfile::tempdir().unwrap();
    let held = RunLock::take(d.path()).unwrap();
    assert!(RunLock::take(d.path()).is_err());
    // What a child being started holds until it execs.
    let childs = held.held.try_clone().unwrap();
    drop(held);
    RunLock::take(d.path()).unwrap();
    drop(childs);
}

#[test]
fn only_root_or_the_keeper_may_own_the_config() {
    assert!(may_own(0, 990) && may_own(990, 990));
    assert!(!may_own(1000, 990));
    assert!(!may_own(1000, 0));
}

#[test]
fn the_keeper_never_runs_as_root() {
    assert!(crate::run::refuse_root(0).is_err());
    crate::run::refuse_root(990).unwrap();
}
