use super::*;

const SECRET: &str = "very-secret-key-value";

struct Fixture {
    dir: tempfile::TempDir,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let creds = dir.path().join("s3.env");
    std::fs::write(
        &creds,
        format!("AWS_ACCESS_KEY_ID=AK\nAWS_SECRET_ACCESS_KEY={SECRET}\n"),
    )
    .unwrap();
    std::fs::set_permissions(&creds, std::fs::Permissions::from_mode(0o600)).unwrap();
    Fixture { dir }
}

impl Fixture {
    fn target(&self, name: &str, endpoint: &str, bucket: &str) -> String {
        let d = self.dir.path().display();
        format!(
            "[[target]]\nname = \"{name}\"\nendpoint = \"{endpoint}\"\nregion = \"r\"\n\
             bucket = \"{bucket}\"\ncredentials_file = \"{d}/s3.env\"\n"
        )
    }

    fn toml(&self, targets: &str) -> String {
        let d = self.dir.path().display();
        format!("work_dir = \"{d}/work\"\n{targets}")
    }

    fn two(&self) -> String {
        self.toml(&format!(
            "{}{}",
            self.target("use", "https://s3.us-east-va.example", "a"),
            self.target("usw", "https://s3.us-west-or.example", "b")
        ))
    }

    fn write(&self, body: &str, mode: u32) -> PathBuf {
        let p = self.dir.path().join("slow.toml");
        let _ = std::fs::remove_file(&p);
        std::fs::write(&p, body).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
        p
    }

    fn load(&self, body: &str) -> Result<SlowTargets> {
        load(&self.write(body, 0o600), "jkbase.app")
    }
}

#[test]
fn two_targets_load_in_order_with_a_private_work_dir() {
    let f = fixture();
    let t = f.load(&f.two()).unwrap();
    let names: Vec<&str> = t.targets().iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["use", "usw"]);
    assert_eq!(t.rank("usw"), Some(1));
    assert_eq!(t.rank("gone"), None);
    let mode = std::fs::metadata(t.work_dir())
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o700);
}

#[test]
fn one_target_is_enough_and_none_is_refused() {
    let f = fixture();
    let one = f.toml(&f.target("use", "https://s3.example", "a"));
    assert_eq!(f.load(&one).unwrap().targets().len(), 1);
    assert!(f.load(&f.toml("")).is_err());
}

#[test]
fn faults_fail_the_load() {
    let f = fixture();
    let good = f.target("use", "https://s3.example", "a");
    let d = f.dir.path().display();
    for (why, body) in [
        (
            "same name twice",
            f.toml(&format!(
                "{good}{}",
                f.target("use", "https://other.example", "b")
            )),
        ),
        (
            "same bucket twice",
            f.toml(&format!(
                "{good}{}",
                f.target("usw", "https://s3.example", "a")
            )),
        ),
        (
            "bad name",
            f.toml(&f.target("Use_1", "https://s3.example", "a")),
        ),
        (
            "our own store",
            f.toml(&f.target("use", "https://storage.jkbase.app", "a")),
        ),
        (
            "plain http",
            f.toml(&f.target("use", "http://s3.example", "a")),
        ),
        (
            "unknown field",
            f.toml(&format!("{good}storage_class = \"standard\"\n")),
        ),
        ("relative work dir", format!("work_dir = \"work\"\n{good}")),
        (
            "relative credentials",
            f.toml(&good.replace(&format!("{d}/s3.env"), "s3.env")),
        ),
        (
            "five targets",
            f.toml(
                &(0..5)
                    .map(|i| f.target(&format!("t{i}"), &format!("https://s{i}.example"), "a"))
                    .collect::<String>(),
            ),
        ),
    ] {
        assert!(f.load(&body).is_err(), "{why}");
    }
}

#[test]
fn a_writable_config_or_readable_credentials_are_refused() {
    let f = fixture();
    let body = f.two();
    assert!(load(&f.write(&body, 0o620), "jkbase.app").is_err());
    std::fs::set_permissions(
        f.dir.path().join("s3.env"),
        std::fs::Permissions::from_mode(0o640),
    )
    .unwrap();
    assert!(f.load(&body).is_err());
}

#[test]
fn errors_never_echo_the_secret() {
    let f = fixture();
    std::fs::write(
        f.dir.path().join("s3.env"),
        format!("AWS_ACCESS_KEY_ID=AK\nAWS_SECRET_ACCESS_KEY={SECRET} x\n"),
    )
    .unwrap();
    let err = format!("{:#}", f.load(&f.two()).err().unwrap());
    assert!(!err.contains(SECRET), "{err}");
}

#[test]
fn the_work_dir_is_swept_of_our_temp_files_only() {
    let f = fixture();
    let work = f.dir.path().join("work");
    std::fs::create_dir(&work).unwrap();
    std::fs::write(work.join(format!("{TEMP_PREFIX}left")), b"x").unwrap();
    f.load(&f.two()).unwrap();
    assert_eq!(std::fs::read_dir(&work).unwrap().count(), 0);
    std::fs::write(work.join("someone-elses"), b"x").unwrap();
    assert!(f.load(&f.two()).is_err());
    assert!(work.join("someone-elses").exists(), "never emptied");
}
