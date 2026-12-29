//! The metadata image of a mail VM (docs/managed-mailboxes-design.md §3.2): the host's facts and the
//! layer list, and nothing of the project's.
//!
//! **An image keeps its layers.** They are taken from the store's `platform.json` once, for the
//! first image; a later one with other facts carries them over as they are. So a new layer in the
//! store changes no VM that exists: only an upgrade does ([`newer_mail_layers`]).

use super::metadata::{BUILD_SEQ, LAYER_PATHS_FILE, TempCleanup, write_fresh};
use super::*;
use jkbase_common::mailbox::MailboxFacts;
use jkbase_orch::build_image::build_ro_ext4_from_dir;
use jkbase_orch::host_io::IoClass;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

/// `platform.json` `runtimes` key of the mail server's layer.
const STALWART_RUNTIME: &str = "stalwart";

/// A path of its own beside `image`, for something on its way in or out of one.
fn beside(image: &Path, kind: &str) -> Result<PathBuf> {
    let parent = image.parent().context("an image is in a directory")?;
    std::fs::create_dir_all(parent)?;
    let seq = BUILD_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    Ok(parent.join(format!(".mail.{}.{seq}.{kind}", std::process::id())))
}

/// What a crash left of those: they may hold a secret. Before anything here makes one.
pub fn sweep_mail_temp(images: &Path) -> std::io::Result<()> {
    let entries = match std::fs::read_dir(images) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    for entry in entries {
        let entry = entry?;
        // No project's image: an id doesn't begin with a dot.
        if entry.file_name().to_string_lossy().starts_with(".mail.") {
            std::fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}

/// The secret passes through it.
fn private_dir(dir: &Path) -> Result<()> {
    Ok(std::fs::DirBuilder::new().mode(0o700).create(dir)?)
}

/// The host-written file `name` of `image`, read without a mount.
fn read_baked(image: &Path, name: &str) -> Result<Option<Vec<u8>>> {
    let dir = beside(image, "read")?;
    let _cleanup = TempCleanup(vec![dir.clone()]);
    private_dir(&dir)?;
    let dest = dir.join("file");
    let found = jkbase_orch::build_output::dump_file(
        image,
        &format!("/{name}"),
        &dest,
        1 << 20,
        IoClass::Service,
    )
    .with_context(|| format!("extract {name} from {}", image.display()))?;
    Ok(if found {
        Some(std::fs::read(&dest)?)
    } else {
        None
    })
}

/// The mail server's layer over the platform's base, as `store_dir` has them now. Each is
/// checked against its digest.
fn plan_from_store(store_dir: &Path) -> Result<LayerPlan> {
    let manifest = read_platform(store_dir)?;
    let stalwart = manifest
        .runtimes
        .get(STALWART_RUNTIME)
        .context("no mail layer in the layer store (tools/ship-stalwart-layer.sh)")?;
    let mut layers = RuntimeLayers::new();
    let mut layer_paths = Vec::new();
    let mut devices = Vec::new();
    for (i, layer) in [&manifest.base, stalwart].into_iter().enumerate() {
        ensure!(
            is_safe_layer_filename(&layer.file),
            "unsafe layer filename {:?}",
            layer.file
        );
        let blob = store_dir.join(&layer.file);
        ensure!(blob.exists(), "layer blob missing: {}", blob.display());
        let want = layer
            .digest
            .strip_prefix("sha256:")
            .unwrap_or(&layer.digest);
        ensure!(
            sha256_hex(&blob)?.eq_ignore_ascii_case(want),
            "layer digest mismatch for {}",
            blob.display()
        );
        // Both are shared, so both have to have one: a mail VM is no place to do without.
        let verity = layer
            .verity
            .clone()
            .with_context(|| format!("layer {} has no dm-verity parameters", layer.file))?;
        let device = device_node(2 + i);
        layers.verity.insert(device.clone(), verity);
        devices.push(device);
        layer_paths.push(blob);
    }
    devices.reverse(); // lowerdir order: the base last
    layers.mail = Some(ServerLayers { layers: devices });
    layers.data_device = Some(device_node(2 + layer_paths.len()));
    Ok(LayerPlan {
        layer_paths,
        runtime_layers: layers,
    })
}

/// The layers `image` names. `None`: there is no image.
fn plan_of_image(image: &Path) -> Result<Option<LayerPlan>> {
    if !image.exists() {
        return Ok(None);
    }
    let layers = read_baked(image, RuntimeLayers::FILE)?.context("the mail image has no layers")?;
    let layer_paths = try_read_layer_paths(image)?;
    for path in &layer_paths {
        ensure!(path.exists(), "layer blob missing: {}", path.display());
    }
    Ok(Some(LayerPlan {
        layer_paths,
        runtime_layers: serde_json::from_slice(&layers).context("the mail image's layers")?,
    }))
}

/// The facts `image` was made with; `None` without an image.
pub fn mail_facts_of(image: &Path) -> Result<Option<MailboxFacts>> {
    if !image.exists() {
        return Ok(None);
    }
    MailboxFacts::find(|name| read_baked(image, name))?
        .context("the mail image has no facts")?
        .map(Some)
        .map_err(|e| anyhow::anyhow!("the mail image: {e}"))
}

/// Make `image` say `facts`; nothing if it does. Only while its VM is down.
pub fn write_mail_image(store_dir: &Path, facts: &MailboxFacts, image: &Path) -> Result<()> {
    facts
        .validate()
        .map_err(|e| anyhow::anyhow!("facts for the mail VM: {e}"))?;
    if mail_facts_of(image)?.as_ref() == Some(facts) {
        plan_of_image(image)?;
        return Ok(());
    }
    let plan = match plan_of_image(image)? {
        Some(plan) => plan,
        None => plan_from_store(store_dir)?,
    };
    write_new_mail_image(&plan, facts, image)
}

/// Make `image` say `facts` and have the store's layers, whatever it had, also if that can't be read any
/// more; nothing if it is so. For a restored disk: an upgrade needs a plane that serves, so none could give
/// it another version while an old one keeps it from serving. Only while its VM is down.
pub fn write_newest_mail_image(store_dir: &Path, facts: &MailboxFacts, image: &Path) -> Result<()> {
    let new = plan_from_store(store_dir)?;
    let has = plan_of_image(image).ok().flatten();
    let says = mail_facts_of(image).ok().flatten();
    if has.is_some_and(|has| has.layer_paths == new.layer_paths) && says.as_ref() == Some(facts) {
        return Ok(());
    }
    write_new_mail_image(&new, facts, image)
}

/// The store's layers, if they aren't those of `image`, which an upgrade is to give it.
pub fn newer_mail_layers(store_dir: &Path, image: &Path) -> Result<Option<LayerPlan>> {
    let has = plan_of_image(image)?.context("the mail VM has no image")?;
    let new = plan_from_store(store_dir)?;
    // By content address.
    Ok((new.layer_paths != has.layer_paths).then_some(new))
}

/// Make `image` say `facts` and have the layers of `plan`, whatever it had. Only while its VM is down.
pub fn write_new_mail_image(plan: &LayerPlan, facts: &MailboxFacts, image: &Path) -> Result<()> {
    facts
        .validate()
        .map_err(|e| anyhow::anyhow!("facts for the mail VM: {e}"))?;
    // Both inside it: the builder makes an image everybody may read, and the secret is in it.
    let work = beside(image, "new")?;
    let _cleanup = TempCleanup(vec![work.clone()]);
    private_dir(&work)?;
    let (stage, tmp) = (work.join("stage"), work.join("image"));
    {
        private_dir(&stage)?;
        write_fresh(&stage.join(facts.file()), &serde_json::to_vec(facts)?)?;
        write_fresh(
            &stage.join(RuntimeLayers::FILE),
            &serde_json::to_vec_pretty(&plan.runtime_layers)?,
        )?;
        write_fresh(
            &stage.join(LAYER_PATHS_FILE),
            &serde_json::to_vec_pretty(&plan.layer_paths)?,
        )?;
    }
    build_ro_ext4_from_dir(&stage, &tmp, 8, IoClass::Service)
        .context("mkfs of the mail VM's metadata image")?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    std::fs::File::open(&tmp)?.sync_all()?;
    std::fs::rename(&tmp, image).context("publish the mail VM's metadata image")?;
    // There for good: what is noted of the disk next goes with these layers.
    let dir = image.parent().context("an image is in a directory")?;
    std::fs::File::open(dir)?
        .sync_all()
        .context("sync the directory of the mail VMs' images")
}

#[cfg(any(test, feature = "test-support"))]
#[path = "mail_store.rs"]
pub(super) mod store;
#[cfg(test)]
#[path = "mail_tests.rs"]
mod tests;
