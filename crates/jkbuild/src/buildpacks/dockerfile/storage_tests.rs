//! The pure decisions behind the Dockerfile container store: where it goes, what GC keeps,
//! which step images a build pins, when it is too full, and which failures are the store's.

use super::{
    GcPlan, is_storage_error, keep_tag, over_wipe_threshold, plan_gc, step_image_ids, store_root,
};
use std::path::Path;

#[test]
fn the_store_persists_only_on_a_mounted_cache_drive() {
    let (cache, scratch) = (Path::new("/cache"), Path::new("/scratch/b"));
    assert_eq!(
        store_root(cache, scratch, true),
        Path::new("/cache/containers/storage")
    );
    assert_eq!(
        store_root(cache, scratch, false),
        Path::new("/scratch/b/containers/storage"),
        "the tmpfs fallback must not hold the store"
    );
}

#[test]
fn gc_keeps_the_last_two_builds_and_numbers_the_next() {
    let listing = "\
localhost/jkbuild-app:latest
docker.io/library/alpine:3.20
localhost/jkbuild-keep:1-1
localhost/jkbuild-keep:1-2
localhost/jkbuild-keep:3-1
localhost/jkbuild-keep:2-1
localhost/jkbuild-keep:2-2
localhost/jkbuild-keep:3-1
<none>:<none>
";
    assert_eq!(
        plan_gc(listing),
        GcPlan {
            stale: vec![
                "localhost/jkbuild-keep:1-1".into(),
                "localhost/jkbuild-keep:1-2".into()
            ],
            next_seq: 4,
        }
    );
}

#[test]
fn gc_of_a_new_or_young_store_removes_nothing() {
    assert_eq!(
        plan_gc(""),
        GcPlan {
            stale: vec![],
            next_seq: 1
        }
    );
    let two = "localhost/jkbuild-keep:7-1\nlocalhost/jkbuild-keep:9-3\n";
    assert_eq!(
        plan_gc(two),
        GcPlan {
            stale: vec![],
            next_seq: 10
        }
    );
}

#[test]
fn gc_ignores_names_that_only_resemble_keep_tags() {
    let listing = "\
localhost/jkbuild-keep:x-1
localhost/jkbuild-keep:5
localhost/jkbuild-keep:5-y
localhost/jkbuild-keeper:1-1
docker.io/localhost/jkbuild-keep:1-1
localhost/jkbuild-keep:1-1
localhost/jkbuild-keep:2-1
localhost/jkbuild-keep:3-1
";
    let plan = plan_gc(listing);
    assert_eq!(plan.stale, vec!["localhost/jkbuild-keep:1-1".to_string()]);
    assert_eq!(plan.next_seq, 4);
}

#[test]
fn keep_tags_round_trip_through_the_gc_plan() {
    let listing: String = (1..=3)
        .flat_map(|s| (1..=2).map(move |i| keep_tag(s, i) + "\n"))
        .collect();
    let plan = plan_gc(&listing);
    assert_eq!(plan.stale, vec![keep_tag(1, 1), keep_tag(1, 2)]);
    assert_eq!(plan.next_seq, 4);
}

#[test]
fn step_images_are_read_from_both_arrow_forms_once_each() {
    let out = "\
STEP 1/4: FROM alpine:3.20 AS deps
STEP 2/4: RUN echo deps > /a
--> Using cache 3f2a1b4c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d5e6f708
--> 3f2a1b4c5d6e
STEP 3/4: FROM alpine:3.20
STEP 4/4: COPY --from=deps /a /a
--> 0123456789ab
COMMIT jkbuild-app:latest
--> 0123456789abcdef
Successfully tagged localhost/jkbuild-app:latest
0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
";
    assert_eq!(
        step_image_ids(out),
        vec![
            "3f2a1b4c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d5e6f708".to_string(),
            "0123456789ab".to_string(),
        ]
    );
}

#[test]
fn step_image_lines_that_are_not_ids_are_skipped() {
    let out = "\
--> Pulling image
--> 3F2A1B4C5D6E
--> 3f2a1b4c5d
--> 3f2a1b4c5d6g
  --> 3f2a1b4c5d6e
-->3f2a1b4c5d6e
--> ; rm -rf /
--> --format=x
--> 3f2a1b4c5d6e3f2a1b4c5d6e3f2a1b4c5d6e3f2a1b4c5d6e3f2a1b4c5d6e3f2a1b4c5d6e
";
    assert!(step_image_ids(out).is_empty());
}

#[test]
fn a_flood_of_forged_step_lines_is_capped() {
    let out: String = (0..5000u64).map(|n| format!("--> {n:012x}\n")).collect();
    assert_eq!(step_image_ids(&out).len(), 1024);
}

#[test]
fn the_store_is_wiped_past_three_quarters_full() {
    assert!(!over_wipe_threshold(100, 25), "exactly 75% in use stays");
    assert!(over_wipe_threshold(100, 24));
    assert!(!over_wipe_threshold(100, 100));
    assert!(over_wipe_threshold(100, 0));
    assert!(!over_wipe_threshold(0, 0), "an unreadable size never wipes");
    assert!(over_wipe_threshold(u64::MAX, 0), "no overflow");
}

#[test]
fn storage_errors_are_told_from_build_errors() {
    let root = Path::new("/cache/containers/storage");
    for line in [
        "Error: creating build container: layer not known",
        "Error: 3f2a1b4c5d6e: image not known",
        "Error: locating item named \"manifest\" for image with ID \"3f2a\": file does not exist",
        "Error: identifier is not a container",
        "Error: readlink /cache/containers/storage/overlay/l/ABCD: no such file or directory",
        "Error: creating build container: reading \"/cache/containers/storage/overlay-layers/layers.json\": unexpected end of JSON input",
        "Error: open /cache/containers/storage/overlay-images/images.lock: input/output error",
        "Error: building at STEP \"RUN make\": mounting new container: creating overlay mount to /cache/containers/storage/overlay/3f2a/merged, mount_data=\"lowerdir=/cache/containers/storage/overlay/l/AB\": no such file or directory",
    ] {
        assert!(
            is_storage_error(&format!("STEP 1/2: FROM alpine\n{line}\n"), root),
            "{line}"
        );
    }
    for line in [
        "Error: building at STEP \"RUN make\": while running runtime: exit status 2",
        "Error: creating build container: initializing source docker://nope:latest: manifest unknown",
        "Error: the Dockerfile has a syntax error",
        "layer not known",
        "error: layer not known",
        "  Error: layer not known",
    ] {
        assert!(!is_storage_error(&format!("{line}\n"), root), "{line}");
    }
    assert!(!is_storage_error("", root));
}

#[test]
fn a_missing_source_in_a_dockerfile_is_not_a_storage_error() {
    let root = Path::new("/cache/containers/storage");
    let merged = "/cache/containers/storage/overlay/3f2a1b4c5d6e/merged";
    for line in [
        // `COPY --from=deps /app/missing .`
        format!(
            "Error: building at STEP \"COPY --from=deps /app/missing .\": checking on sources \
             under \"{merged}\": copier: stat: \"/app/missing\": no such file or directory"
        ),
        // `RUN --mount=type=bind,from=deps,source=/missing,target=/m true`
        format!(
            "Error: building at STEP \"RUN --mount=type=bind,from=deps,source=/missing,target=/m \
             true\": resolving mountpoints for container \"x\": lstat {merged}/missing: no such \
             file or directory"
        ),
        // A missing source whose name reads like a storage error, in the quoted instruction.
        "Error: building at STEP \"COPY layer-not-known image not known .\": checking on \
         sources under \"/x\": no such file or directory"
            .to_string(),
        // A tenant path that spells the store's own records out, quoted and under a merged rootfs.
        format!(
            "Error: building at STEP \"COPY --from=deps /cache/containers/storage/overlay/l/x .\": \
             lstat {merged}/cache/containers/storage/overlay/l/x: no such file or directory"
        ),
        // The overlay mount, failing for something other than a missing lower layer.
        format!(
            "Error: mounting new container: creating overlay mount to {merged}: invalid argument"
        ),
    ] {
        assert!(!is_storage_error(&format!("{line}\n"), root), "{line}");
    }
}
