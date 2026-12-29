use super::*;
use crate::database::tests::why;

/// The mail server's program, as a shell script: `export` and `console` are what each does.
fn read(export: &str, console: &str) -> (&'static str, String) {
    let dir = tempfile::tempdir().unwrap();
    let script = format!("if [ \"$1\" = --export ]; then {export}\nelse {console}\nfi");
    let program = || {
        let mut c = Command::new("sh");
        c.args(["-c", &script, "sh"]).env("ROOT", dir.path());
        c
    };
    why(read_whole(dir.path(), &dir.path().join("log"), program).map(drop))
}

/// As the program does it: into the files of the directory it is told.
const EXPORT: &str = r#"
    [ "$EXPORT_TYPES" = data,registry,changelog,queue,report,telemetry,tasks ] || exit 9
    for p in a b c d e f g h i j l n o p q r s u v w x; do
        echo "Exporting database to $2/subspace_$p."
        echo values > "$ROOT$2/subspace_$p"
        [ -s "$ROOT$2/subspace_$p" ] && exit 8
    done; true"#;
const CONSOLE: &str = r#"
    echo "Data Store CLI"
    while printf '> '; read -r what from to; do
        case $what in
            scan) case $from in k*) n=107;; m*) n=109;; t*) n=116;; y*) n=121;; z*) n=122;; esac
                echo "Scanning from [$n, 0] to [$n, 255]"
                head -c 3000000 /dev/zero | tr '\0' k; echo ' : > Scanning from [1';;
            exit) echo Exiting...; break;;
        esac
    done"#;

#[test]
fn a_store_read_to_its_end_is_good_and_nothing_of_it_is_kept() {
    assert_eq!(read(EXPORT, CONSOLE), ("good", String::new()));
}

#[test]
fn damage_no_listing_reads_is_bad() {
    let found = "echo 'Failed: SST corrupted: secret' >&2";
    for (export, console) in [
        (format!("{found}; exit 1"), CONSOLE.into()),
        // The console panics.
        (EXPORT.into(), format!("{found}; exit 101")),
    ] {
        let (verdict, why) = read(&export, &console);
        assert!(verdict == "bad" && !why.contains("secret"), "{why}");
    }
}

#[test]
fn a_part_left_out_or_a_program_that_fails_is_not_told() {
    for (export, console) in [
        (EXPORT.replace(" x;", ";"), CONSOLE.into()),
        ("echo help".into(), CONSOLE.into()),
        ("exit 1".into(), CONSOLE.into()),
        ("echo SST corrupted; kill -9 $$".into(), CONSOLE.into()),
        (
            "echo 'SST corrupted (os error 5)'; exit 1".into(),
            CONSOLE.into(),
        ),
        (EXPORT.into(), "echo help".into()),
        (EXPORT.into(), "exit 101".into()),
        (EXPORT.into(), CONSOLE.replace("z*) n=122", "z*) n=121")),
        (EXPORT.into(), CONSOLE.replace("Exiting...", "")),
        (EXPORT.into(), CONSOLE.replace("break", "exit 3")),
    ] {
        let (verdict, why) = read(&export, &console);
        assert_eq!(verdict, "could not tell", "{why}: {export} {console}");
    }
}

#[test]
fn a_store_cut_before_its_first_start_was_done_is_not_told_with_words_for_it() {
    let said = "echo 'Could not retrieve database schema version.' >&2; exit 1";
    let (verdict, why) = read(said, CONSOLE);
    assert_eq!(verdict, "could not tell");
    assert!(why.contains("first start"), "{why}");
}
