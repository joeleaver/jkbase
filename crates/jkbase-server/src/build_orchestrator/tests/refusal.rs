//! A build VM on a host whose build network was refused at boot (no socket destroy).

use super::*;

/// A target that needs a build VM, on a `BuildNetwork::Refused` host, fails EARLY: before the
/// per-language warm cache is provisioned and before any build memory is reserved. The tenant
/// sees only the neutral message, never the operator's reason (host kernel config).
#[tokio::test]
async fn refused_build_network_fails_a_vm_target_before_cache_and_memory() {
    use jkbase_control::store::{BuildPhase, Store};
    let data = scratch_dir("jkb-refused");
    let src = data.join("src");
    let put = |rel: &str, c: &str| {
        let p = src.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, c).unwrap();
    };
    put(
        "jkbase.toml",
        "[project]\nname = \"rf\"\n[servers.api]\nsource = \"api\"\nport = 3000\n",
    );
    put("api/package.json", "{\"name\":\"api\"}");
    put("api/index.js", "console.log('hi')");
    // A toolchain image for the target to select (never booted), so the build gets as far as
    // the VM path rather than failing on a missing toolchain.
    std::fs::create_dir_all(data.join("toolchains")).unwrap();
    std::fs::write(data.join("toolchains/node.ext4"), b"not a real image").unwrap();

    let store = Store::open(&data.join("t.redb")).unwrap();
    save_building_record(&store, "rf", 1);
    // Registered, so the project has a generation and `warm_cache::provision` WOULD attach a
    // cache here: the "nothing provisioned" assertion below only means something if a
    // provision that ran would have left an image behind.
    crate::build_orchestrator::onbox::register_project(&store, "rf");
    // An empty budget no build VM fits: reaching the reservation fails at once with its own
    // error, so a refusal that came AFTER the reservation (or none at all) can't produce the
    // neutral message asserted below.
    let budget = crate::build_mem_budget::BuildMemBudget::new(0, Duration::from_secs(1));
    let deps = host_only_deps(
        &data,
        store,
        BuildNetwork::Refused(NO_SOCKET_DESTROY.to_string()),
        budget,
    );

    // A test job: held for the call, as the control API's deploy lock would be.
    let (_lock_held, lock) = jkbase_control::api::DeployLockWitness::standalone();
    let err = run_project_build("rf".into(), 1, tar_gz(&src), BuildOptions::default(), Arc::clone(&deps), lock)
        .await
        .expect_err("a build VM on a refused build network must fail");
    let err = format!("{err:#}");
    assert!(err.contains(BUILDS_UNAVAILABLE), "{err}");
    assert!(
        !err.contains("CONFIG_INET_DIAG_DESTROY"),
        "operator detail leaked: {err}"
    );

    // The tenant-visible target detail is exactly the neutral message.
    let record = deps
        .store
        .get_build("rf", 1)
        .unwrap()
        .expect("build record");
    let target = record
        .targets
        .iter()
        .find(|t| t.name == "api")
        .expect("api target row");
    assert_eq!(target.phase, BuildPhase::Failed);
    assert_eq!(target.detail.as_deref(), Some(BUILDS_UNAVAILABLE));

    // Refused before the warm cache: nothing was provisioned under the project's cache dir.
    assert!(
        !data.join("buildcache").join("rf").exists(),
        "no warm cache may be provisioned for a refused build"
    );

    let _ = std::fs::remove_dir_all(&data);
}
