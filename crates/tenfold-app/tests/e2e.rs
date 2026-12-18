//! End to end without the internet, through the same code the app's screens run:
//! pack a synthetic game, share it on 127.0.0.1, download it with the Download flow
//! (page link as pasted, pause and resume, restart and automatic retry), find the
//! game's folder in a synthetic Steam library, install, and compare byte for byte.

mod common;

use std::net::TcpListener;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use common::{assert_installed, make_game, make_steam, wait};
use tenfold_app::download::{Download, Stage};
use tenfold_app::ops::{self, FolderState, PackPlan, Public, Sharing};
use tenfold_app::presets::Preset;
use tenfold_app::settings::PendingDownload;
use tenfold_app::{space, steam};
use tenfold_share::serve::{ServeEvents, ServeOptions, Server, Transfer};
use tenfold_store::NoProgress;

fn pack(src: &Path, store: &Path) {
    let packed = ops::pack(
        &PackPlan {
            src: src.to_path_buf(),
            store: store.to_path_buf(),
            preset: Preset::Fast,
            exclude: vec!["ExampleGame/Saved".into()],
            unreal: false,
        },
        Arc::new(NoProgress),
    )
    .unwrap();
    assert_eq!(packed.ingest.files, 6);
    assert_eq!(packed.excluded_files, 2);
}

/// Tick the flow until it is Done; panic on Failed.
fn until_done(dl: &mut Download) {
    wait(120, "download", || {
        dl.tick();
        match &dl.stage {
            Stage::Done { .. } => Some(()),
            Stage::Failed { error, .. } => panic!("download failed: {error:?}"),
            _ => None,
        }
    });
}

/// Install the downloaded store into the Steam game's folder the app would suggest.
fn install_into_steam(base: &Path, store: &Path, src: &Path) {
    let steam_dir = make_steam(base);
    let libs = steam::libraries(&steam_dir.root).unwrap();
    let info = ops::store_info(store).unwrap();
    let (li, ai) = steam::best_match(&libs, &info.tops).expect("the game is found in Steam");
    let dest = libs[li].game_dir(&libs[li].apps[ai]);
    assert_eq!(libs[li].apps[ai].name, "Example Game");
    assert_eq!(dest, steam_dir.game_dir);
    let need = ops::install_need(&info, &dest);
    assert!(need.fits(space::free_space(&dest).unwrap()));
    let r = ops::install(store, &dest, &NoProgress).unwrap();
    assert_eq!(r.files, 6);
    // The older ExampleGame.exe that was there is replaced.
    assert_eq!(r.replaced, 1);
    assert_installed(src, &dest);
}

#[test]
fn pack_share_download_install() {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("game");
    let store = t.path().join("store");
    make_game(&src);
    pack(&src, &store);

    // The owner shares on this PC only (no tunnel in tests).
    let mut sharing = Sharing::start(&store, None).unwrap();
    assert_eq!(sharing.public(), Public::Off);
    assert!(sharing.local_url.starts_with("http://127.0.0.1:"));

    // The friend pastes the page link, with stray spaces and quotes.
    let mut dl = Download::new(t.path().join("Downloads"));
    dl.link = format!("  \"{}\"  ", sharing.local_url);
    dl.check().unwrap();
    let p = wait(60, "link check", || {
        dl.tick();
        match &dl.stage {
            Stage::Ready(p) => Some(p.clone()),
            Stage::Failed { error, .. } => panic!("check failed: {error:?}"),
            _ => None,
        }
    });
    assert_eq!(p.folder, FolderState::Empty);
    assert!(p.blocker().is_none(), "{:?}", p.blocker());
    assert!(p.dir.starts_with(t.path().join("Downloads")));
    assert_eq!(p.need.present, 0);
    assert_eq!(p.need.total, p.manifest.total_bytes);

    // Start, pause straight away, resume.
    dl.start().unwrap();
    let running = dl.pending().unwrap();
    assert!(!running.paused);
    dl.pause();
    wait(60, "pause", || {
        dl.tick();
        matches!(dl.stage, Stage::Paused(_) | Stage::Done { .. }).then_some(())
    });
    if let Stage::Paused(_) = dl.stage {
        assert!(dl.pending().unwrap().paused);
        dl.start().unwrap();
    }
    until_done(&mut dl);
    assert!(dl.pending().is_none());
    let downloaded = dl.finished().unwrap().to_path_buf();
    assert_eq!(downloaded, p.dir);
    let Stage::Done { result, .. } = &dl.stage else {
        unreachable!()
    };
    assert!(result.check.is_ok());

    // The same link again finds the finished download in the same folder.
    let mut again = Download::new(t.path().join("Downloads"));
    again.link = sharing.local_url.replace("/manifest.json", "");
    again.check().unwrap();
    let p2 = wait(60, "second check", || {
        again.tick();
        match &again.stage {
            Stage::Ready(p) => Some(p.clone()),
            _ => None,
        }
    });
    assert_eq!(p2.folder, FolderState::SameDownload);
    assert_eq!(p2.need.to_write, 0);

    // The owner sees the transfers.
    assert!(sharing.stats().bytes_sent >= p.manifest.total_bytes);
    assert!(sharing.log.snapshot().completed_files >= p.manifest.total_files);
    sharing.stop();

    install_into_steam(t.path(), &downloaded, &src);
}

/// Records nothing (the server's events are not under test here).
struct Quiet;
impl ServeEvents for Quiet {
    fn transfer(&self, _: &Transfer) {}
}

#[test]
fn restart_while_offline_waits_and_resumes() {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("game");
    let store = t.path().join("store");
    make_game(&src);
    pack(&src, &store);

    // A port with nothing listening on it yet.
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let token = "resumetest123";
    let pending = PendingDownload {
        url: format!("http://127.0.0.1:{port}/{token}/manifest.json"),
        dir: t.path().join("dl"),
        paused: false,
    };

    // The app opens with a download recorded as running; the link does not answer.
    let mut dl = Download::new(t.path().join("Downloads"));
    dl.resume(&pending);
    assert_eq!(dl.pending(), Some(pending.clone()));
    wait(90, "a scheduled retry", || {
        dl.tick();
        match &dl.stage {
            Stage::Waiting { error, .. } => Some(error.clone()),
            Stage::Failed { error, .. } => panic!("gave up instead of waiting: {error:?}"),
            _ => None,
        }
    });
    assert!(dl.retry_in().is_some());
    // Still saved, so closing the app now keeps it.
    assert_eq!(dl.pending(), Some(pending.clone()));

    // The owner starts sharing again on that port; "Try now" carries on by itself.
    let server = Arc::new(
        Server::new(
            &store,
            ServeOptions {
                bind: ([127, 0, 0, 1], port).into(),
                token: Some(token.into()),
                ..ServeOptions::default()
            },
        )
        .unwrap(),
    );
    let stop = Arc::new(AtomicBool::new(false));
    let runner = {
        let (server, stop) = (server.clone(), stop.clone());
        std::thread::spawn(move || server.run(&stop, &Quiet, std::time::Duration::from_secs(1)))
    };
    dl.start().unwrap();
    until_done(&mut dl);
    assert_eq!(dl.finished(), Some(pending.dir.as_path()));
    stop.store(true, Ordering::Relaxed);
    runner.join().unwrap().unwrap();

    install_into_steam(t.path(), &pending.dir, &src);
}
