//! End to end hub flow over HTTP: account, pack, push, ref conflicts, release, deploy and the
//! agent long poll.

use crate::{Config, routes};
use beacon_core::{
    api::*,
    hub::Hub,
    model::{Commit, Loader, Tree},
};
use std::time::Duration;

async fn start() -> (tempfile::TempDir, String) {
    let tmp = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = Config { addr, data: tmp.path().into(), public_url: None, open_registration: true, max_object_mb: 8 };
    let app = routes::router(routes::AppState::open(config).unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (tmp, format!("http://{addr}"))
}

/// Uploads a one-file tree + commit and returns the commit id.
async fn upload_commit(hub: &Hub, parents: Vec<String>, msg: &str) -> String {
    let tree = serde_json::to_vec(&Tree::new("1.21.1", Loader::default())).unwrap();
    let tree_id = beacon_core::hash::sha512(&tree);
    hub.put_object(&tree_id, tree).await.unwrap();
    let commit = Commit { format: 1, tree: tree_id, parents, author: "a".into(), message: msg.into(), time: 0 };
    let bytes = serde_json::to_vec(&commit).unwrap();
    let id = beacon_core::hash::sha512(&bytes);
    hub.put_object(&id, bytes).await.unwrap();
    id
}

#[tokio::test]
async fn publish_and_deploy_flow() {
    let (_tmp, base) = start().await;
    let anon = Hub::new(&base, None);
    let auth = anon.register(&Credentials { username: "doc".into(), password: "longpassword".into() }).await.unwrap();
    let hub = Hub::new(&base, Some(auth.token));

    let pack = hub
        .create_pack(&NewPack {
            name: "Pack".into(),
            description: String::new(),
            minecraft: "1.21.1".into(),
            loader: Loader::default(),
        })
        .await
        .unwrap();
    let c1 = upload_commit(&hub, vec![], "one").await;
    assert!(hub.missing(vec![c1.clone()]).await.unwrap().is_empty());
    hub.update_ref(&pack.id, "main", &RefUpdate { old: None, new: c1.clone(), force: false }).await.unwrap();

    // A stale `old` is rejected so pushes never silently drop someone else's versions.
    let c2 = upload_commit(&hub, vec![c1.clone()], "two").await;
    assert!(hub.update_ref(&pack.id, "main", &RefUpdate { old: None, new: c2.clone(), force: false }).await.is_err());
    hub.update_ref(&pack.id, "main", &RefUpdate { old: Some(c1), new: c2.clone(), force: false }).await.unwrap();

    let release =
        hub.create_release(&pack.id, &NewRelease { commit: c2.clone(), name: "v1".into(), notes: String::new() }).await.unwrap();
    let public = anon.public_pack(&pack.code.to_lowercase()).await.unwrap();
    assert_eq!(public.latest.unwrap().commit, c2);

    let server = hub
        .create_server(&pack.id, &NewServer { name: "s1".into(), mode: ServerMode::Service, address: "mc:25565".into() })
        .await
        .unwrap();
    let agent = Hub::new(&base, Some(server.token));
    assert!(agent.agent_poll(0, None).await.unwrap().target.is_none());
    assert!(agent.library().await.is_err(), "server tokens can't act as users");

    // A waiting agent is woken by the deploy instead of waiting out its poll.
    let waiting = tokio::spawn(async move {
        let started = std::time::Instant::now();
        let poll = agent.agent_poll(20, None).await.unwrap();
        (poll, started.elapsed(), agent)
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    hub.deploy(&pack.id, &DeployRequest { release: release.id, servers: DeployTargets::All(AllServers::All) }).await.unwrap();
    let (poll, elapsed, agent) = waiting.await.unwrap();
    assert!(elapsed < Duration::from_secs(5));
    let target = poll.target.unwrap();
    assert_eq!(target.commit, c2);

    agent
        .agent_report(&AgentReport {
            deployment: Some(target.deployment),
            status: "done".into(),
            message: "ok".into(),
            commit: Some(c2.clone()),
            agent: None,
        })
        .await
        .unwrap();
    assert!(agent.agent_poll(0, None).await.unwrap().target.is_none());
    let servers = hub.servers(&pack.id).await.unwrap();
    assert_eq!(servers[0].current_commit.as_deref(), Some(c2.as_str()));
    assert!(servers[0].online);
}

#[tokio::test]
async fn wrong_passwords_lock_password_sign_in_for_a_while() {
    let (_tmp, base) = start().await;
    let anon = Hub::new(&base, None);
    let good = Credentials { username: "doc".into(), password: "longpassword".into() };
    let auth = anon.register(&good).await.unwrap();
    let wrong = Credentials { password: "wrongpassword".into(), ..good.clone() };
    // Fired at once: the limit holds for parallel guesses too.
    let guesses: Vec<_> = (0..20)
        .map(|_| {
            let (a, w) = (Hub::new(&base, None), wrong.clone());
            tokio::spawn(async move { a.login(&w).await.unwrap_err().to_string() })
        })
        .collect();
    let mut errors = vec![];
    for g in guesses {
        errors.push(g.await.unwrap());
    }
    assert_eq!(errors.iter().filter(|e| e.contains("too many")).count(), 10, "{errors:?}");
    assert!(anon.login(&good).await.unwrap_err().to_string().contains("too many"));
    // Signed in clients are unaffected.
    assert!(Hub::new(&base, Some(auth.token)).library().await.is_ok());
    // Other casings of the name are the same account and share the limit.
    let shouted = Credentials { username: "DOC".into(), ..wrong.clone() };
    assert!(anon.login(&shouted).await.unwrap_err().to_string().contains("too many"));
    // Unknown usernames are limited the same way, so guessing names gets no free attempts.
    let ghost = Credentials { username: "ghost".into(), password: "whatever1".into() };
    for _ in 0..10 {
        assert!(!anon.login(&ghost).await.unwrap_err().to_string().contains("too many"));
    }
    assert!(anon.login(&ghost).await.unwrap_err().to_string().contains("too many"));
}

#[tokio::test]
async fn device_login() {
    let (_tmp, base) = start().await;
    let anon = Hub::new(&base, None);
    let user = anon.register(&Credentials { username: "doc".into(), password: "longpassword".into() }).await.unwrap();
    let start = anon.device_start().await.unwrap();
    assert!(anon.device_poll(&start.device_code).await.unwrap().is_none());
    Hub::new(&base, Some(user.token)).device_approve(&start.user_code.to_lowercase()).await.unwrap();
    let got = anon.device_poll(&start.device_code).await.unwrap().unwrap();
    assert_eq!(got.user.username, "doc");
    assert!(anon.device_poll(&start.device_code).await.is_err(), "codes are single use");
}

#[tokio::test]
async fn updating_mods_keeps_disabled_ones_disabled() {
    use beacon_core::{
        fetch::no_progress,
        instance,
        model::{Entry, Source},
        repo,
        sources::modrinth::Update,
    };
    let (tmp, base) = start().await;
    let register = Credentials { username: "doc".into(), password: "longpassword".into() };
    let hub = Hub::new(&base, Some(Hub::new(&base, None).register(&register).await.unwrap().token));
    let dir = tmp.path().join("pack");
    instance::create(&dir, "Pack", "1.21.1", &Loader::default()).unwrap();
    let repo = repo::Repo::init(&dir, repo::local_config("Pack")).unwrap();
    let mods = repo.game_dir().join("mods");
    std::fs::create_dir_all(&mods).unwrap();
    let list = || {
        let names = std::fs::read_dir(&mods).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap());
        let mut names: Vec<_> = names.filter(|n| !n.starts_with('.')).collect();
        names.sort();
        names
    };
    let old = ["late-1.jar.disabled", "off-1.jar.disabled", "on-0.jar", "on-1.jar", "same.jar.disabled"];
    for name in old {
        std::fs::write(mods.join(name), "old").unwrap();
    }
    let mut updates = vec![];
    // Since the check for updates, `late` was turned off and `gone` removed. `on` is there twice.
    for (path, filename) in [
        ("on-0.jar", "on-2.jar"),
        ("on-1.jar", "on-2.jar"),
        ("off-1.jar.disabled", "off-2.jar"),
        ("same.jar.disabled", "same.jar"),
        ("late-1.jar", "late-2.jar"),
        ("gone-1.jar", "gone-2.jar"),
    ] {
        // Any download will do: the hub serves the new file.
        let bytes = format!("new {filename}").into_bytes();
        let hash = beacon_core::hash::sha512(&bytes);
        let source = Some(Source::Url { url: format!("{base}/api/objects/{hash}") });
        let entry = Entry { source, ..Entry::bare(hash.clone(), bytes.len() as u64) };
        hub.put_object(&hash, bytes).await.unwrap();
        updates.push(Update { path: format!("mods/{path}"), current: None, filename: filename.into(), entry });
    }

    // A download that turns out wrong at its end, when the others are there: none of those stay next
    // to the mods they were to replace.
    let big = vec![0; 4 << 20];
    let hash = beacon_core::hash::sha512(&big);
    hub.put_object(&hash, big).await.unwrap();
    let mut broken = updates.clone();
    broken[2].entry.source = Some(Source::Url { url: format!("{base}/api/objects/{hash}") });
    assert!(repo.apply_updates(broken, &no_progress).await.is_err());
    assert_eq!(list(), old);
    // One that keeps its name may be new already, and then its source is known.
    let same = std::fs::read_to_string(mods.join("same.jar.disabled")).unwrap();
    assert!(same == "old" || repo.scan().unwrap().files["mods/same.jar.disabled"].source.is_some());

    repo.apply_updates(updates, &no_progress).await.unwrap();
    assert_eq!(list(), ["late-2.jar.disabled", "off-2.jar.disabled", "on-2.jar", "same.jar.disabled"]);
    assert_eq!(std::fs::read_to_string(mods.join("same.jar.disabled")).unwrap(), "new same.jar");
    assert!(repo.scan().unwrap().files["mods/off-2.jar.disabled"].source.is_some(), "the new files keep their source");
}

#[tokio::test]
async fn rolled_back_deploys_are_not_resent() {
    let (_tmp, base) = start().await;
    let auth =
        Hub::new(&base, None).register(&Credentials { username: "doc".into(), password: "longpassword".into() }).await.unwrap();
    let hub = Hub::new(&base, Some(auth.token));
    let pack = hub
        .create_pack(&NewPack {
            name: "Pack".into(),
            description: String::new(),
            minecraft: "1.21.1".into(),
            loader: Loader::default(),
        })
        .await
        .unwrap();
    let c1 = upload_commit(&hub, vec![], "one").await;
    let r1 =
        hub.create_release(&pack.id, &NewRelease { commit: c1.clone(), name: "v1".into(), notes: String::new() }).await.unwrap();
    let s = hub
        .create_server(&pack.id, &NewServer { name: "s".into(), mode: ServerMode::Service, address: "mc".into() })
        .await
        .unwrap();
    let agent = Hub::new(&base, Some(s.token));
    let deploy = |release: String| DeployRequest { release, servers: DeployTargets::All(AllServers::All) };
    let report =
        |status: &str| AgentReport { deployment: None, status: status.into(), message: String::new(), commit: None, agent: None };

    hub.deploy(&pack.id, &deploy(r1.id.clone())).await.unwrap();
    assert!(agent.agent_poll(0, None).await.unwrap().target.is_some());
    agent.agent_report(&report("rolledback")).await.unwrap();
    assert!(agent.agent_poll(0, None).await.unwrap().target.is_none());
    // Restarting the supervisor reports "running"; the rolled back deploy must stay put.
    agent.agent_report(&report("running")).await.unwrap();
    assert!(agent.agent_poll(0, None).await.unwrap().target.is_none());
    // A new deploy is offered again.
    hub.deploy(&pack.id, &deploy(r1.id)).await.unwrap();
    assert!(agent.agent_poll(0, None).await.unwrap().target.is_some());
}

#[tokio::test]
async fn server_updates_download_before_anything_changes() {
    use beacon_core::{
        fetch::{Fetcher, no_progress},
        hash::sha512,
        model::{Entry, Source},
        server,
        store::ObjectStore,
    };
    let (tmp, base) = start().await;
    let register = Credentials { username: "doc".into(), password: "longpassword".into() };
    let hub = Hub::new(&base, Some(Hub::new(&base, None).register(&register).await.unwrap().token));
    let mut tree = Tree::new("1.21.1", Loader::default());
    // The hub stands in for the site mods are downloaded from. Two of them have the same content.
    for (path, text) in [("mods/a.jar", "jar"), ("mods/b.jar", "jar"), ("config/a.toml", "one")] {
        let hash = sha512(text.as_bytes());
        hub.put_object(&hash, text.into()).await.unwrap();
        let source = path.starts_with("mods/").then(|| Source::Url { url: format!("{base}/api/objects/{hash}") });
        tree.files.insert(path.into(), Entry { source, ..Entry::bare(hash, text.len() as u64) });
    }
    let dir = tmp.path().join("server");
    let store = ObjectStore::new(dir.join(".beacon/objects"));
    let fetcher = Fetcher::new(Some(store.clone()), Some(base));
    server::prefetch(&dir, &tree, &fetcher, &no_progress).await.unwrap();
    assert!(!dir.join("mods").exists() && !dir.join("config").exists(), "the running server is left alone");

    // With the hub's copies gone, applying only works from what was downloaded before.
    std::fs::remove_dir_all(tmp.path().join("objects")).unwrap();
    server::apply_tree(&dir, &tree, &fetcher, &no_progress).await.unwrap();
    let read = |path: &str| std::fs::read_to_string(dir.join(path)).unwrap();
    assert_eq!([read("mods/a.jar"), read("mods/b.jar"), read("config/a.toml")], ["jar", "jar", "one"]);

    // Downloads left over from another version aren't used.
    let mut config = |text: &str| {
        tree.files.insert("config/a.toml".into(), Entry::bare(store.put(text.as_bytes()).unwrap(), text.len() as u64));
        tree.clone()
    };
    server::prefetch(&dir, &config("two"), &fetcher, &no_progress).await.unwrap();
    server::apply_tree(&dir, &config("three"), &fetcher, &no_progress).await.unwrap();
    assert_eq!(read("config/a.toml"), "three");

    // A version that can't be downloaded says so and leaves nothing behind.
    let mut broken = config("four");
    broken.files.insert("mods/gone.jar".into(), Entry::bare(sha512(b"gone"), 4));
    assert!(server::prefetch(&dir, &broken, &fetcher, &no_progress).await.is_err());
    assert!(!dir.join(".beacon/objects-next").exists());
}

#[tokio::test]
async fn rollback_publishes_old_files_as_a_new_release_and_deploys_it() {
    use beacon_core::{fetch::no_progress, instance, model::LoaderKind, ops, repo};
    let (tmp, base) = start().await;
    let auth =
        Hub::new(&base, None).register(&Credentials { username: "doc".into(), password: "longpassword".into() }).await.unwrap();
    let hub = Hub::new(&base, Some(auth.token));

    let dir = tmp.path().join("pack");
    instance::create(&dir, "Pack", "1.21.1", &Loader { kind: LoaderKind::Fabric, version: Some("0.16.9".into()) }).unwrap();
    let repo = repo::Repo::init(&dir, repo::local_config("Pack")).unwrap();
    let cfg = repo.game_dir().join("config/a.toml");
    std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();
    std::fs::write(&cfg, "1").unwrap();
    let v1 = repo.commit("v1", "doc").await.unwrap();
    ops::publish(&repo, &hub, "1.0", "").await.unwrap();
    std::fs::write(&cfg, "2").unwrap();
    repo.commit("v2", "doc").await.unwrap();
    ops::publish(&repo, &hub, "1.1", "").await.unwrap();
    let pack = repo.config().unwrap().remote.unwrap().pack;
    hub.create_server(&pack, &NewServer { name: "s1".into(), mode: ServerMode::Service, address: "mc:25565".into() })
        .await
        .unwrap();

    let r = ops::rollback(&repo, Some(&hub), &v1, "doc", &no_progress).await.unwrap();
    assert_eq!(std::fs::read_to_string(&cfg).unwrap(), "1");
    assert_eq!(repo.commit_tree(&r.commit).unwrap(), repo.commit_tree(&v1).unwrap());
    assert_eq!(repo.log("HEAD", 10).unwrap().len(), 3, "history only moves forward");
    assert_eq!(r.release.unwrap().name, "1.0 (rollback)");
    assert_eq!(r.servers, 1);
    assert_eq!(hub.servers(&pack).await.unwrap()[0].target_commit.as_deref(), Some(r.commit.as_str()));
}

#[tokio::test]
async fn console_and_actions_are_relayed_between_owner_and_server() {
    let (_tmp, base) = start().await;
    let anon = Hub::new(&base, None);
    let owner = Hub::new(
        &base,
        Some(anon.register(&Credentials { username: "doc".into(), password: "longpassword".into() }).await.unwrap().token),
    );
    let other = Hub::new(
        &base,
        Some(anon.register(&Credentials { username: "eve".into(), password: "longpassword".into() }).await.unwrap().token),
    );
    let pack = owner
        .create_pack(&NewPack {
            name: "P".into(),
            description: String::new(),
            minecraft: "1.21.1".into(),
            loader: Loader::default(),
        })
        .await
        .unwrap();
    let created = owner
        .create_server(&pack.id, &NewServer { name: "S".into(), mode: ServerMode::Service, address: "x:25565".into() })
        .await
        .unwrap();
    let (sid, agent) = (created.server.id.clone(), Hub::new(&base, Some(created.token)));
    // The hub has nothing from the agent yet (as after a hub restart), so it asks for its state.
    assert!(agent.agent_poll(0, None).await.unwrap().resync);

    let backup = Backup {
        id: "backups/a.zip".into(),
        source: "FTB Backups".into(),
        note: "a.zip".into(),
        size: 1,
        created: 0,
        full: false,
    };
    agent
        .agent_console(&AgentConsole {
            lines: vec!["Done (3.2s)!".into()],
            backups: Some(vec![backup.clone()]),
            running: Some(true),
            retention: None,
        })
        .await
        .unwrap();
    let v = owner.console(&sid, None, 0).await.unwrap();
    assert_eq!((v.lines, v.backups, v.running, v.next), (vec!["Done (3.2s)!".to_string()], vec![backup], true, 1));
    assert!(!agent.agent_poll(0, None).await.unwrap().resync);

    // A viewer waiting after the cursor is woken by the next line.
    let waiting = tokio::spawn({
        let owner = owner.clone();
        let sid = sid.clone();
        async move { owner.console(&sid, Some(1), 10).await.unwrap() }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    agent.agent_console(&AgentConsole { lines: vec!["Steve joined the game".into()], ..Default::default() }).await.unwrap();
    let v = tokio::time::timeout(Duration::from_secs(3), waiting).await.unwrap().unwrap();
    assert_eq!(v.lines, vec!["Steve joined the game".to_string()]);

    // Actions reach a long polling agent right away, once.
    let polling = tokio::spawn({
        let agent = agent.clone();
        async move { agent.agent_poll(20, None).await.unwrap() }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    owner.server_action(&sid, &ServerAction::Command("list".into())).await.unwrap();
    let p = tokio::time::timeout(Duration::from_secs(3), polling).await.unwrap().unwrap();
    assert_eq!(p.actions, vec![ServerAction::Command("list".into())]);
    assert!(agent.agent_poll(0, None).await.unwrap().actions.is_empty());

    // Retention changes only go to agents that report a rule, as older ones can't read them.
    let keep = ServerAction::SetRetention(Retention { keep: Some(3), ..Default::default() });
    assert!(owner.server_action(&sid, &keep).await.is_err());
    let report = AgentConsole { backups: Some(vec![]), retention: Some(Retention::default()), ..Default::default() };
    agent.agent_console(&report).await.unwrap();
    assert_eq!(owner.console(&sid, None, 0).await.unwrap().retention, Some(Retention::default()));
    let zero = ServerAction::SetRetention(Retention { keep: Some(0), ..Default::default() });
    assert!(owner.server_action(&sid, &zero).await.is_err());
    owner.server_action(&sid, &keep).await.unwrap();
    assert_eq!(agent.agent_poll(0, None).await.unwrap().actions, vec![keep]);

    // Only the owner can watch or control the server.
    assert!(other.console(&sid, None, 0).await.is_err());
    assert!(other.server_action(&sid, &ServerAction::Stop).await.is_err());
}

#[tokio::test]
async fn update_is_only_relayed_to_agents_that_report_a_version() {
    let (_tmp, base) = start().await;
    let anon = Hub::new(&base, None);
    let owner = Hub::new(
        &base,
        Some(anon.register(&Credentials { username: "doc".into(), password: "longpassword".into() }).await.unwrap().token),
    );
    let pack = owner
        .create_pack(&NewPack {
            name: "P".into(),
            description: String::new(),
            minecraft: "1.21.1".into(),
            loader: Loader::default(),
        })
        .await
        .unwrap();
    let created = owner
        .create_server(&pack.id, &NewServer { name: "S".into(), mode: ServerMode::Service, address: "x:25565".into() })
        .await
        .unwrap();
    let (sid, agent) = (created.server.id.clone(), Hub::new(&base, Some(created.token)));
    let update = ServerAction::Update("0.2.0".into());
    let report = |agent_version: Option<&str>| AgentReport {
        deployment: None,
        status: "running".into(),
        message: String::new(),
        commit: None,
        agent: agent_version.map(Into::into),
    };

    // An old agent can't parse `update`, so the hub refuses it.
    agent.agent_report(&report(None)).await.unwrap();
    assert!(owner.server_action(&sid, &update).await.is_err());

    agent.agent_report(&report(Some("0.1.0"))).await.unwrap();
    assert_eq!(owner.servers(&pack.id).await.unwrap()[0].agent_version.as_deref(), Some("0.1.0"));
    owner.server_action(&sid, &update).await.unwrap();
    assert_eq!(agent.agent_poll(0, None).await.unwrap().actions, vec![update.clone()]);

    // An old agent taking the token back over clears the version again.
    agent.agent_report(&report(None)).await.unwrap();
    assert!(owner.server_action(&sid, &update).await.is_err());
}

#[tokio::test]
async fn sharing_puts_saved_versions_on_the_hub_without_a_release() {
    use beacon_core::{
        fetch::no_progress,
        instance, ops,
        ops::JoinAs,
        repo::{self, Role},
    };
    let (tmp, base) = start().await;
    let anon = Hub::new(&base, None);
    let register = |name: &str| Credentials { username: name.into(), password: "longpassword".into() };
    let hub = Hub::new(&base, Some(anon.register(&register("doc")).await.unwrap().token));

    let dir = tmp.path().join("pack");
    instance::create(&dir, "Pack", "1.21.1", &Loader::default()).unwrap();
    let repo = repo::Repo::init(&dir, repo::local_config("Pack")).unwrap();
    let v1 = repo.commit("v1", "doc").await.unwrap();
    let remote = ops::share(&repo, &hub).await.unwrap().unwrap();
    assert_eq!(repo.config().unwrap().role, Role::Owner);
    assert_eq!(hub.refs(&remote.pack).await.unwrap()["main"], v1);
    assert!(hub.releases(&remote.pack).await.unwrap().is_empty(), "sharing doesn't publish a release");

    std::fs::create_dir_all(repo.game_dir().join("config")).unwrap();
    std::fs::write(repo.game_dir().join("config/a.toml"), "1").unwrap();
    let v2 = repo.commit("v2", "doc").await.unwrap();
    assert_eq!(ops::share(&repo, &hub).await.unwrap(), Some(remote.clone()), "same pack on later saves");
    assert_eq!(hub.refs(&remote.pack).await.unwrap()["main"], v2);

    // Players' copies follow the owner and are never shared as packs of their own.
    ops::publish(&repo, &hub, "1.0", "").await.unwrap();
    let player = ops::join(&hub, &remote.code, &tmp.path().join("player"), JoinAs::Play, "doc", &no_progress).await.unwrap();
    assert_eq!(ops::share(&player, &hub).await.unwrap(), None);
}

#[tokio::test]
async fn first_push_uploads_every_object_big_and_small() {
    use beacon_core::{instance, ops, repo};
    let (tmp, base) = start().await;
    let register = Credentials { username: "doc".into(), password: "longpassword".into() };
    let hub = Hub::new(&base, Some(Hub::new(&base, None).register(&register).await.unwrap().token));
    let dir = tmp.path().join("pack");
    instance::create(&dir, "Pack", "1.21.1", &Loader::default()).unwrap();
    let repo = repo::Repo::init(&dir, repo::local_config("Pack")).unwrap();
    std::fs::create_dir_all(repo.game_dir().join("config")).unwrap();
    for i in 0..100 {
        std::fs::write(repo.game_dir().join(format!("config/{i}.toml")), format!("id = {i}")).unwrap();
    }
    for i in 0..6u8 {
        std::fs::write(repo.game_dir().join(format!("config/big{i}.dat")), vec![i; 300 * 1024]).unwrap();
    }
    let tip = repo.commit("v1", "doc").await.unwrap();
    ops::share(&repo, &hub).await.unwrap();
    let objects = repo.objects_for(&[tip]).unwrap();
    assert_eq!(objects.len(), 108, "a commit, a tree and 106 files");
    assert!(hub.missing(objects).await.unwrap().is_empty());
}

#[tokio::test]
async fn owners_edit_their_pack_on_another_machine_and_roll_back_by_release_name() {
    use beacon_core::{
        fetch::no_progress,
        instance,
        ops::{self, JoinAs},
        repo::{self, Role},
    };
    let (tmp, base) = start().await;
    let anon = Hub::new(&base, None);
    let register = |name: &str| Credentials { username: name.into(), password: "longpassword".into() };
    let hub = Hub::new(&base, Some(anon.register(&register("doc")).await.unwrap().token));
    let eve = Hub::new(&base, Some(anon.register(&register("eve")).await.unwrap().token));

    // Vanilla, so joining doesn't fetch the companion mod.
    let dir = tmp.path().join("desktop/pack");
    instance::create(&dir, "Pack", "1.21.1", &Loader::default()).unwrap();
    let repo = repo::Repo::init(&dir, repo::local_config("Pack")).unwrap();
    let cfg = repo.game_dir().join("config/a.toml");
    std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();
    std::fs::write(&cfg, "1").unwrap();
    repo.commit("v1", "doc").await.unwrap();
    ops::publish(&repo, &hub, "1.0", "").await.unwrap();
    std::fs::write(&cfg, "2").unwrap();
    repo.commit("v2", "doc").await.unwrap();
    ops::push(&repo, &hub, false).await.unwrap();
    let code = repo.config().unwrap().remote.unwrap().code;

    let laptop = tmp.path().join("laptop");
    assert!(ops::join(&eve, &code, &laptop, JoinAs::Edit, "eve", &no_progress).await.is_err(), "only the owner edits");
    let other = ops::join(&hub, &code, &laptop, JoinAs::Edit, "doc", &no_progress).await.unwrap();
    let read = || std::fs::read_to_string(other.game_dir().join("config/a.toml")).unwrap();
    assert_eq!(other.config().unwrap().role, Role::Owner);
    assert_eq!(read(), "2", "starts from the newest saved version, not the last release");
    assert_eq!(other.log("HEAD", 10).unwrap().len(), 2);

    ops::rollback(&other, Some(&hub), "1.0", "doc", &no_progress).await.unwrap();
    assert_eq!(read(), "1");
}

#[tokio::test]
async fn forks_download_only_the_versions_they_use() {
    use beacon_core::{
        fetch::no_progress,
        instance,
        ops::{self, JoinAs},
        repo,
    };
    let (tmp, base) = start().await;
    let register = Credentials { username: "doc".into(), password: "longpassword".into() };
    let hub = Hub::new(&base, Some(Hub::new(&base, None).register(&register).await.unwrap().token));
    let dir = tmp.path().join("pack");
    instance::create(&dir, "Pack", "1.21.1", &Loader::default()).unwrap();
    let owner = repo::Repo::init(&dir, repo::local_config("Pack")).unwrap();
    let save = async |name: &str| {
        std::fs::create_dir_all(owner.game_dir().join("config")).unwrap();
        std::fs::write(owner.game_dir().join("config").join(name), name).unwrap();
        owner.commit(name, "doc").await.unwrap()
    };

    let old = save("a").await;
    let first = save("b").await;
    ops::publish(&owner, &hub, "1.0", "").await.unwrap();
    let code = owner.config().unwrap().remote.unwrap().code;
    let fork = ops::join(&hub, &code, &tmp.path().join("fork"), JoinAs::Fork, "eve", &no_progress).await.unwrap();
    assert!(fork.store.has(&first) && !fork.store.has(&old), "the version it copies, not the ones before");
    assert_eq!(fork.log("HEAD", 10).unwrap().len(), 1, "a copy has its own history");

    // Several versions later, the merge still has the right base: local edits stay, nothing conflicts.
    std::fs::write(fork.game_dir().join("config/mine"), "mine").unwrap();
    fork.commit("mine", "eve").await.unwrap();
    let skipped = save("c").await;
    save("d").await;
    ops::publish(&owner, &hub, "1.1", "").await.unwrap();
    assert!(ops::check_upstream(&fork).await.unwrap().available);
    assert!(ops::pull_upstream(&fork, &no_progress).await.unwrap().conflicts.is_empty());
    fork.commit("pulled", "eve").await.unwrap();
    assert!(["a", "b", "c", "d", "mine"].iter().all(|f| fork.game_dir().join("config").join(f).is_file()));
    assert!(!fork.store.has(&skipped));
    assert!(!ops::check_upstream(&fork).await.unwrap().available);
}

#[tokio::test]
async fn joining_brings_the_history_even_after_a_cut_short_download() {
    use beacon_core::{
        fetch::no_progress,
        instance,
        ops::{self, JoinAs},
        repo,
        store::ObjectStore,
    };
    let (tmp, base) = start().await;
    let register = Credentials { username: "doc".into(), password: "longpassword".into() };
    let hub = Hub::new(&base, Some(Hub::new(&base, None).register(&register).await.unwrap().token));
    let dir = tmp.path().join("pack");
    instance::create(&dir, "Pack", "1.21.1", &Loader::default()).unwrap();
    let owner = repo::Repo::init(&dir, repo::local_config("Pack")).unwrap();
    std::fs::create_dir_all(owner.game_dir().join("config")).unwrap();
    let mut versions = vec![];
    for i in 0..4 {
        std::fs::write(owner.game_dir().join("config/a.toml"), "x".repeat(i)).unwrap();
        versions.push(owner.commit(&format!("v{i}"), "doc").await.unwrap());
    }
    ops::publish(&owner, &hub, "1.0", "").await.unwrap();
    let code = owner.config().unwrap().remote.unwrap().code;
    for how in [JoinAs::Play, JoinAs::Edit] {
        let joined = ops::join(&hub, &code, &tmp.path().join(format!("{how:?}")), how, "doc", &no_progress).await.unwrap();
        assert_eq!(joined.log("HEAD", 10).unwrap().len(), 4, "{how:?}");
        // A connection lost after the newest version leaves this behind; the next pull fills it in.
        for id in &versions[..3] {
            std::fs::remove_file(joined.store.path(id)).unwrap();
        }
        assert_eq!(joined.log("HEAD", 10).unwrap().len(), 1);
        ops::pull(&joined, &hub, &no_progress).await.unwrap();
        assert_eq!(joined.log("HEAD", 10).unwrap().len(), 4, "{how:?}");
    }

    // Players can join and update even if the hub no longer has an old version. They get the others.
    std::fs::remove_file(ObjectStore::new(tmp.path().join("objects")).path(&versions[0])).unwrap();
    let late = ops::join(&hub, &code, &tmp.path().join("late"), JoinAs::Play, "eve", &no_progress).await.unwrap();
    assert!(versions[1..].iter().all(|v| late.commit_tree(v).is_ok()));
    // Editors would miss it, so they are told and nothing is installed.
    let desk = tmp.path().join("desk");
    assert!(ops::join(&hub, &code, &desk, JoinAs::Edit, "doc", &no_progress).await.is_err());
    assert!(instance::list(&[desk]).is_empty());
    std::fs::write(owner.game_dir().join("config/a.toml"), "new").unwrap();
    owner.commit("v4", "doc").await.unwrap();
    ops::publish(&owner, &hub, "1.1", "").await.unwrap();
    ops::update_subscribed(&late, &no_progress).await.unwrap();
    assert_eq!(std::fs::read_to_string(late.game_dir().join("config/a.toml")).unwrap(), "new");
}
