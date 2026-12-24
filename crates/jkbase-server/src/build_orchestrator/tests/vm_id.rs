//! The build VM id: host-wide names (jail, cgroup leaf) hang off it, so two builds may never
//! share one, whatever their projects, numbers and target names.

use super::*;
use std::collections::HashSet;

fn target(kind: TargetKind, name: &str) -> TargetSpec {
    let cfg: ProjectConfig = toml::from_str("[servers.x]\nsource = \"x\"\nport = 3000\n").unwrap();
    let mut spec = enumerate_targets(&cfg).remove(0);
    spec.kind = kind;
    spec.name = name.into();
    spec
}

#[test]
fn a_build_vm_id_is_unique_per_project_build_and_target() {
    let long = "a-name-longer-than-sixteen";
    let names = [
        "app",
        "App",
        "api_v1",
        "api-v1",
        "api.v1",
        "-app",
        "\u{e9}",
        "\u{e8}",
        "",
        long,
        "a-name-longer-than-sixteen-2",
        // With the last two projects: `a` `1` `server` `1serverx`, `a1server` `1` `server` `x`.
        "1serverx",
        "x",
    ];
    // Ids and names chosen so that some would run together if joined.
    let projects = [
        "shop",
        "shop-1",
        "shop-1-app",
        "1",
        "11",
        "b1-s-app",
        "a",
        "a1server",
    ];
    let mut seen = HashSet::new();
    let mut n = 0;
    for project in projects {
        for build in [1, 11, 111, u64::MAX] {
            for kind in [TargetKind::Function, TargetKind::Server, TargetKind::Static] {
                for name in names {
                    let id = build_vm_id(project, build, &target(kind, name));
                    assert!(id.len() <= 64, "{id}");
                    // Used verbatim by the jailer, the cgroup and the host I/O group.
                    assert_eq!(jkbase_orch::jailer::sanitize_id(&id).unwrap(), id);
                    assert!(id.starts_with(&format!("b{build}-")), "{id}");
                    seen.insert(id);
                    n += 1;
                }
            }
        }
    }
    assert_eq!(seen.len(), n, "two builds share an id");
}

/// Two new projects' first builds of the same target reach the jailer under different ids.
/// The jailer here only records the id it was given, then fails.
#[tokio::test]
async fn two_projects_first_builds_get_their_own_jails() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let data = scratch_dir("jkb-vm-id");
    let src = data.join("src");
    std::fs::create_dir_all(src.join("app")).unwrap();
    std::fs::write(
        src.join("jkbase.toml"),
        "[project]\nname = \"x\"\n[servers.app]\nsource = \"app\"\nport = 3000\n",
    )
    .unwrap();
    std::fs::write(src.join("app/package.json"), "{\"name\":\"app\"}").unwrap();
    for d in ["toolchains", "bj", "cg"] {
        std::fs::create_dir_all(data.join(d)).unwrap();
    }
    std::fs::write(data.join("toolchains/node.ext4"), b"not a real image").unwrap();
    std::fs::write(data.join("kernel"), b"not a real kernel").unwrap();
    let ids = data.join("ids");
    let jailer = data.join("jailer");
    std::fs::write(
        &jailer,
        format!("#!/bin/sh\necho \"$2\" >> {}\nexit 1\n", ids.display()),
    )
    .unwrap();
    std::fs::set_permissions(&jailer, std::fs::Permissions::from_mode(0o755)).unwrap();

    let store = jkbase_control::store::Store::open(&data.join("t.redb")).unwrap();
    let mem = crate::build_mem_budget::BuildMemBudget::new(1 << 20, Duration::from_secs(5));
    let mut deps = host_only_build_deps(&data, store, BuildNetwork::Offline, mem);
    let me = std::fs::metadata(&data).unwrap();
    (deps.uid, deps.gid) = (me.uid(), me.gid());
    deps.jailer_bin = jailer;
    deps.firecracker_bin = "/fc".into();
    deps.kernel_path = data.join("kernel");
    deps.cgroup_mount = data.join("cg");
    deps.parent_cgroup = "build".into();
    deps.scratch_size_bytes = 1 << 20;
    deps.output_size_bytes = 1 << 20;
    let deps = Arc::new(deps);
    for project in ["alpha", "beta"] {
        save_building_record(&deps.store, project, 1);
        let (_held, lock) = jkbase_control::api::DeployLockWitness::standalone();
        let upload = tar_gz(&src);
        run_project_build(
            project.into(),
            1,
            upload,
            BuildOptions::default(),
            deps.clone(),
            lock,
        )
        .await
        .expect_err("this jailer boots nothing");
    }

    let ids = std::fs::read_to_string(&ids).unwrap();
    let ids: Vec<&str> = ids.lines().collect();
    assert_eq!(ids.len(), 2, "both builds reached the jailer: {ids:?}");
    assert_ne!(ids[0], ids[1], "two projects' builds share a jail");
    let _ = std::fs::remove_dir_all(&data);
}
