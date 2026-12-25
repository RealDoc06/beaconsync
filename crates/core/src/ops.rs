//! High level workflows that combine the repo with a hub: publish, push, join, fork,
//! following releases and pulling upstream changes.

use crate::{
    api::{AllServers, DeployRequest, DeployTargets, NewPack, NewRelease, PackPatch, RefUpdate, Release},
    fetch::OnProgress,
    hub::Hub,
    import, instance,
    merge::MergeResult,
    model::{Commit, Tree},
    repo::{PackConfig, Remote, Repo, Role, Upstream},
    sources::modrinth,
    store::ObjectStore,
};
use anyhow::{Context, Result, bail};
use futures::{StreamExt, TryStreamExt, stream};
use serde::Serialize;
use std::{
    collections::{HashSet, VecDeque},
    path::Path,
};

/// Downloads one version's commit and tree into `store`, without the history behind it: all it
/// takes to install that version or merge it in.
pub async fn fetch_tree(hub: &Hub, store: &ObjectStore, commit: &str) -> Result<Tree> {
    if !store.has(commit) {
        store.put_verified(commit, &hub.get_object(commit).await?)?;
    }
    let c: Commit = store.get_json(commit)?;
    if !store.has(&c.tree) {
        store.put_verified(&c.tree, &hub.get_object(&c.tree).await?)?;
    }
    store.get_json(&c.tree)
}

/// Downloads a commit and its history (commits + trees, not blobs) into the local store.
pub async fn fetch_commit(repo: &Repo, hub: &Hub, commit: &str) -> Result<()> {
    let mut queue = VecDeque::from([commit.to_string()]);
    let mut seen = HashSet::new();
    let mut trees = HashSet::new();
    let commits = async {
        while let Some(id) = queue.pop_front() {
            if !seen.insert(id.clone()) {
                continue;
            }
            // Having a commit doesn't mean having what came before it: an earlier download may have
            // been cut short.
            if !repo.store.has(&id) {
                repo.store.put_verified(&id, &hub.get_object(&id).await?)?;
            }
            let c: Commit = repo.read_commit(&id)?;
            if !repo.store.has(&c.tree) {
                trees.insert(c.tree);
            }
            queue.extend(c.parents);
        }
        Ok(())
    }
    .await;
    // Commits come one by one, since each names the one before it. Their trees don't have to. If a
    // commit is missing, the ones after it still get theirs.
    let trees = stream::iter(trees)
        .map(|t| async move { repo.store.put_verified(&t, &hub.get_object(&t).await?) })
        .buffer_unordered(8)
        .try_collect()
        .await;
    commits.and(trees)
}

/// Installs a version to play while the ones before it arrive. Playing doesn't need those, so they
/// can't fail the install: what is missing comes with the next update.
async fn checkout_with_history(repo: &Repo, hub: &Hub, commit: &str, tree: &Tree, on: OnProgress<'_>) -> Result<()> {
    let history = async {
        if let Err(e) = fetch_commit(repo, hub, commit).await {
            tracing::warn!("older versions not downloaded: {e:#}");
        }
    };
    futures::join!(repo.checkout_tree(tree, None, on), history).0
}

/// Objects up to this many bytes are uploaded many at once (see [`push`]).
const SMALL_OBJECT: u64 = 256 * 1024;

/// Uploads everything reachable from the branch tip that the hub lacks, then moves the
/// hub's branch. Refuses to overwrite newer remote history unless `force`.
pub async fn push(repo: &Repo, hub: &Hub, force: bool) -> Result<String> {
    let cfg = repo.config()?;
    let remote = cfg.remote.context("this pack is not published yet")?;
    let local = repo.branch_commit(&remote.branch)?.context("nothing saved on this branch yet")?;
    let remote_tip = hub.refs(&remote.pack).await?.get(&remote.branch).cloned();
    if remote_tip.as_deref() == Some(local.as_str()) {
        return Ok(local);
    }
    if let Some(r) = &remote_tip
        && !force
        && !repo.is_ancestor(r, &local)
    {
        bail!("the hub has versions you don't have yet; pull first");
    }
    let known: HashSet<String> = match &remote_tip {
        Some(r) if repo.store.has(r) => repo.log(r, usize::MAX)?.into_iter().map(|e| e.id).collect(),
        _ => HashSet::new(),
    };
    let commits: Vec<String> = repo.log(&local, usize::MAX)?.into_iter().map(|e| e.id).filter(|id| !known.contains(id)).collect();
    let missing = hub.missing(repo.objects_for(&commits)?).await?;
    // Configs are small, so sending them is mostly waiting on the network: many at once. Bigger
    // objects are held in memory while they upload, so only a few.
    let is_small = |h: &String| repo.store.has(h) && std::fs::metadata(repo.store.path(h)).is_ok_and(|m| m.len() <= SMALL_OBJECT);
    let (small, big): (Vec<_>, Vec<_>) = missing.into_iter().partition(is_small);
    for (objects, at_once) in [(small, 32), (big, 4)] {
        stream::iter(objects)
            .map(|h| async move {
                // Reading blocks, so off this task: otherwise the objects are still read one by one.
                let (store, id) = (repo.store.clone(), h.clone());
                let bytes = tokio::task::spawn_blocking(move || store.get(&id)).await??;
                hub.put_object(&h, bytes).await
            })
            .buffer_unordered(at_once)
            .try_collect::<()>()
            .await?;
    }
    hub.update_ref(&remote.pack, &remote.branch, &RefUpdate { old: remote_tip, new: local.clone(), force }).await?;
    Ok(local)
}

/// Creates the pack on the hub the first time it is published.
pub async fn ensure_remote(repo: &Repo, hub: &Hub) -> Result<Remote> {
    let mut cfg = repo.config()?;
    if let Some(r) = &cfg.remote
        && cfg.role == Role::Owner
    {
        return Ok(r.clone());
    }
    let tree = repo.head_tree()?.context("save a version before publishing")?;
    let pack = hub
        .create_pack(&NewPack {
            name: cfg.name.clone(),
            description: String::new(),
            minecraft: tree.minecraft.clone(),
            loader: tree.loader.clone(),
        })
        .await?;
    let remote = Remote { hub: hub.base.clone(), pack: pack.id, code: pack.code, branch: "main".into() };
    cfg.remote = Some(remote.clone());
    cfg.role = Role::Owner;
    repo.save_config(&cfg)?;
    Ok(remote)
}

/// Puts a pack you work on onto the hub: creates it there the first time (which gives it a
/// share code and lets servers be installed from it) and pushes the branch the hub follows
/// (other branches stay local until published from, which moves the hub to them). Run after
/// tracking a pack and after each save. Packs joined to play follow someone else's and are
/// left alone (`None`).
pub async fn share(repo: &Repo, hub: &Hub) -> Result<Option<Remote>> {
    if repo.config()?.role == Role::Subscriber {
        return Ok(None);
    }
    let remote = ensure_remote(repo, hub).await?;
    push(repo, hub, false).await?;
    Ok(Some(remote))
}

/// Pushes the current branch and creates a release players and servers can follow.
pub async fn publish(repo: &Repo, hub: &Hub, name: &str, notes: &str) -> Result<Release> {
    if repo.is_dirty()? {
        bail!("save your changes as a version before publishing");
    }
    let mut remote = ensure_remote(repo, hub).await?;
    if let crate::repo::Head::Branch(b) = repo.head()?
        && b != remote.branch
    {
        // Publishing from another branch publishes that branch.
        remote.branch = b;
        let mut cfg = repo.config()?;
        cfg.remote = Some(remote.clone());
        repo.save_config(&cfg)?;
    }
    let commit = push(repo, hub, false).await?;
    let tree = repo.commit_tree(&commit)?;
    hub.patch_pack(&remote.pack, &PackPatch { minecraft: Some(tree.minecraft), loader: Some(tree.loader), ..Default::default() })
        .await?;
    hub.create_release(&remote.pack, &NewRelease { commit, name: name.into(), notes: notes.into() }).await
}

/// What a rollback did: the new version, and the release and servers when published.
#[derive(Serialize, Debug)]
pub struct Rollback {
    pub commit: String,
    pub release: Option<Release>,
    pub servers: usize,
}

/// Rolls the pack back to an older version for everyone. The old files are saved as a new
/// version (history only moves forward, so players, servers and forks keep following), then,
/// when `hub` is given and the pack is published, released and deployed to every server.
/// `rev` is a version, branch or, for published packs, a release name like "v1.0".
pub async fn rollback(repo: &Repo, hub: Option<&Hub>, rev: &str, author: &str, on: OnProgress<'_>) -> Result<Rollback> {
    let releases = match (hub, repo.config()?.remote) {
        (Some(hub), Some(remote)) => hub.releases(&remote.pack).await?,
        _ => vec![],
    };
    let target = match repo.resolve(rev) {
        Ok(c) => c,
        Err(e) => releases.iter().find(|r| r.name == rev).map(|r| r.commit.clone()).ok_or(e)?,
    };
    // A release made on another machine may not be here yet.
    if let Some(hub) = hub
        && !repo.store.has(&target)
    {
        fetch_commit(repo, hub, &target).await?;
    }
    let label = releases
        .into_iter()
        .find(|r| r.commit == target)
        .map(|r| r.name)
        .unwrap_or_else(|| repo.read_commit(&target).map(|c| c.message).unwrap_or_default());
    repo.restore(&target, on).await?;
    let commit = if repo.is_dirty()? {
        repo.commit(&format!("Rolled back to \"{label}\""), author).await?
    } else {
        repo.head_commit()?.context("nothing saved yet")?
    };
    let (Some(hub), Some(_)) = (hub, repo.config()?.remote) else {
        return Ok(Rollback { commit, release: None, servers: 0 });
    };
    let release = publish(repo, hub, &format!("{label} (rollback)"), &format!("Rolled back to {label}")).await?;
    let pack = repo.config()?.remote.context("pack is not published")?.pack;
    let servers = if hub.servers(&pack).await?.is_empty() {
        0
    } else {
        let req = DeployRequest { release: release.id.clone(), servers: DeployTargets::All(AllServers::All) };
        hub.deploy(&pack, &req).await?.servers.len()
    };
    Ok(Rollback { commit, release: Some(release), servers })
}

/// How a published pack is joined.
#[derive(Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum JoinAs {
    /// Follow the owner's releases (subscriber).
    Play,
    /// An editable copy that can pull upstream changes later.
    Fork,
    /// The owner's own pack on another machine: saves, publishes and deploys as the pack
    /// itself, starting from the newest version saved on the hub.
    Edit,
}

/// Clones a published pack by share code into a new instance.
pub async fn join(hub: &Hub, code: &str, root: &Path, how: JoinAs, author: &str, on: OnProgress<'_>) -> Result<Repo> {
    let info = hub.public_pack(code).await?;
    let latest = info.latest.clone().context("this pack has no published version yet")?;
    let start = match how {
        JoinAs::Edit => {
            let me = hub.me().await.context("sign in to edit your pack")?;
            if me.username != info.owner {
                bail!("{} belongs to {}; make your own copy instead", info.name, info.owner);
            }
            hub.refs(&info.id).await?.remove("main").unwrap_or_else(|| latest.commit.clone())
        }
        JoinAs::Play | JoinAs::Fork => latest.commit.clone(),
    };
    let name = if how == JoinAs::Fork { format!("{} (fork)", info.name) } else { info.name.clone() };
    let dir = instance::unique_dir(root, &name);
    let tmp = Repo::init(&dir, crate::repo::local_config(&name))?;
    let tree = fetch_tree(hub, &tmp.store, &start).await?;
    if how == JoinAs::Edit {
        // Editors publish from the history and go back to old versions, so joining fails without it.
        fetch_commit(&tmp, hub, &start).await?;
    }
    instance::create(&dir, &name, &tree.minecraft, &tree.loader)?;
    let remote = || Remote { hub: hub.base.clone(), pack: info.id.clone(), code: info.code.clone(), branch: "main".into() };
    let config = match how {
        JoinAs::Fork => PackConfig {
            name: name.clone(),
            upstream: Some(Upstream::Beacon {
                hub: hub.base.clone(),
                code: info.code.clone(),
                name: info.name.clone(),
                commit: latest.commit.clone(),
                base_tree: tmp.read_commit(&latest.commit)?.tree,
            }),
            ..crate::repo::local_config(&name)
        },
        JoinAs::Play => {
            PackConfig { name: name.clone(), role: Role::Subscriber, remote: Some(remote()), ..crate::repo::local_config(&name) }
        }
        JoinAs::Edit => {
            PackConfig { name: name.clone(), role: Role::Owner, remote: Some(remote()), ..crate::repo::local_config(&name) }
        }
    };
    let repo = Repo::init(&dir, config)?;
    if how == JoinAs::Play {
        checkout_with_history(&repo, hub, &start, &tree, on).await?;
    } else {
        // An editor has the history already, and a copy starts its own.
        repo.checkout_tree(&tree, None, on).await?;
    }
    if let Err(e) = crate::companion::install(&repo).await {
        tracing::warn!("companion mod not installed: {e:#}");
    }
    match how {
        JoinAs::Fork => {
            repo.commit(&format!("Forked {} {}", info.name, latest.name), author).await?;
        }
        JoinAs::Play => {
            repo.set_branch("main", &start)?;
            if hub.me().await.is_ok() {
                hub.join(&info.code).await.ok();
            }
        }
        JoinAs::Edit => repo.set_branch("main", &start)?,
    }
    Ok(repo)
}

#[derive(Serialize, Clone, Debug)]
pub struct UpdateInfo {
    pub available: bool,
    pub name: String,
    pub commit: Option<String>,
    pub current: Option<String>,
}

/// For subscribed packs: is there a newer release than what is installed?
pub async fn check_release(repo: &Repo) -> Result<UpdateInfo> {
    let cfg = repo.config()?;
    let remote = cfg.remote.context("not linked to a hub")?;
    let info = Hub::new(&remote.hub, None).public_pack(&remote.code).await?;
    let current = repo.head_commit()?;
    let latest = info.latest;
    Ok(UpdateInfo {
        available: latest.as_ref().is_some_and(|l| Some(&l.commit) != current.as_ref()),
        name: latest.as_ref().map(|l| l.name.clone()).unwrap_or_default(),
        commit: latest.map(|l| l.commit),
        current,
    })
}

/// Installs the newest release of a subscribed pack (local edits are replaced).
pub async fn update_subscribed(repo: &Repo, on: OnProgress<'_>) -> Result<UpdateInfo> {
    let info = check_release(repo).await?;
    let Some(commit) = info.commit.clone().filter(|_| info.available) else {
        return Ok(info);
    };
    let remote = repo.config()?.remote.context("not linked")?;
    let hub = Hub::new(&remote.hub, None);
    let tree = fetch_tree(&hub, &repo.store, &commit).await?;
    checkout_with_history(repo, &hub, &commit, &tree, on).await?;
    repo.set_branch(&remote.branch, &commit)?;
    std::fs::write(repo.root.join(".beacon/HEAD"), format!("ref: refs/heads/{}\n", remote.branch))?;
    Ok(UpdateInfo { available: false, ..info })
}

/// For owners editing on several machines: brings in hub versions newer than local ones.
pub async fn pull(repo: &Repo, hub: &Hub, on: OnProgress<'_>) -> Result<Option<MergeResult>> {
    let remote = repo.config()?.remote.context("not published")?;
    let Some(tip) = hub.refs(&remote.pack).await?.get(&remote.branch).cloned() else {
        return Ok(None);
    };
    fetch_commit(repo, hub, &tip).await?;
    let local = repo.branch_commit(&remote.branch)?;
    match local {
        None => {
            repo.set_branch(&remote.branch, &tip)?;
            repo.checkout_tree(&repo.commit_tree(&tip)?, None, on).await?;
            Ok(None)
        }
        Some(l) if l == tip || repo.is_ancestor(&tip, &l) => Ok(None),
        Some(_) => Ok(Some(repo.merge(&tip, on).await?)),
    }
}

#[derive(Serialize, Clone, Debug)]
pub struct UpstreamInfo {
    pub available: bool,
    pub name: String,
    pub version: String,
}

/// Checks whether the pack this one was forked/imported from has a newer version.
pub async fn check_upstream(repo: &Repo) -> Result<UpstreamInfo> {
    // A merged but unsaved upstream pull counts as synced.
    let upstream = repo.pending_upstream().or(repo.config()?.upstream).context("this pack has no upstream")?;
    match upstream {
        Upstream::Beacon { hub, code, name, commit, .. } => {
            let info = Hub::new(&hub, None).public_pack(&code).await?;
            let latest = info.latest.context("upstream has no releases")?;
            Ok(UpstreamInfo { available: latest.commit != commit, name, version: latest.name })
        }
        Upstream::Modrinth { project, name, version, .. } => {
            let latest = modrinth::versions(&project, None, None).await?.into_iter().next().context("no versions")?;
            Ok(UpstreamInfo { available: latest.id != version, name, version: latest.version_number })
        }
    }
}

/// Merges the newest upstream version into the working tree. Your own changes are kept;
/// files both sides changed are returned as conflicts.
pub async fn pull_upstream(repo: &Repo, on: OnProgress<'_>) -> Result<MergeResult> {
    if repo.is_dirty()? {
        bail!("save or discard your changes before pulling upstream");
    }
    match repo.config()?.upstream.context("this pack has no upstream")? {
        Upstream::Beacon { hub, code, name, .. } => {
            let h = Hub::new(&hub, None);
            let latest = h.public_pack(&code).await?.latest.context("upstream has no releases")?;
            let theirs = fetch_tree(&h, &repo.store, &latest.commit).await?;
            let tree_id = repo.read_commit(&latest.commit)?.tree;
            let next = Upstream::Beacon { hub, code, name, commit: latest.commit, base_tree: tree_id };
            repo.merge_upstream(&theirs, next, on).await
        }
        Upstream::Modrinth { project, name, .. } => {
            let v = modrinth::versions(&project, None, None).await?.into_iter().next().context("no versions")?;
            let file = v.primary_file().context("no file")?;
            let tmp = instance::data_dir().join("downloads").join(&file.filename);
            crate::fetch::download(&file.url, &file.hashes.sha512, &tmp).await?;
            let (_, theirs) = import::mrpack_tree(&tmp, &repo.store).await?;
            std::fs::remove_file(&tmp).ok();
            let base_tree = repo.store_tree(&theirs)?;
            let next = Upstream::Modrinth { project, name, version: v.id, base_tree };
            repo.merge_upstream(&theirs, next, on).await
        }
    }
}

/// Address of an online server running this pack, so "Play" can drop players straight in.
pub async fn server_address(repo: &Repo) -> Option<String> {
    let remote = repo.config().ok()?.remote?;
    let info = Hub::new(&remote.hub, None).public_pack(&remote.code).await.ok()?;
    info.servers.into_iter().find(|s| s.online).map(|s| s.address)
}
