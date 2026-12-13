//! 実機のcolima（`default`）と動いているデーモンに対し、削除が一覧に映るまでの画面の状態を確かめる。
//! 自分で作った`wk-lag-`のリソースだけを消す。

use super::bridge::{Bridge, image_key, volume_key};
use super::confirm::PendingAction;
use super::state::{GuiState, Polled, StateWatcher};
use crate::colima::Colima;
use crate::i18n::Lang;
use crate::paths;
use crate::snapshot::{DockerState, DockerSummary};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

const PROFILE: &str = "default";
const IMAGE: &str = "busybox:1.37.0";
const FRAME: Duration = Duration::from_millis(16);

fn docker(args: &[&str]) -> String {
    let out = Command::new("docker")
        .args(["--context", "colima"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "docker {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

struct Gui {
    state: GuiState,
    watcher: StateWatcher,
    bridge: Bridge,
}

impl Gui {
    fn new() -> Gui {
        let path_env = std::env::var("PATH").unwrap();
        let colima = Colima::new(paths::find_binary("colima", &path_env).unwrap());
        let mut state = GuiState::new();
        state.preferred = Some(PROFILE.into());
        Gui {
            state,
            watcher: StateWatcher::new(paths::data_dir().unwrap().join("state.json")),
            bridge: Bridge::spawn(colima, Lang::En, || {}, Arc::new(|_, _| Ok(()))).unwrap(),
        }
    }

    /// 画面の1コマ。`App::draw`と同じ順で取り込む。
    fn frame(&mut self) {
        std::thread::sleep(FRAME);
        if let Polled::Loaded(s) = self.watcher.poll(Instant::now()) {
            self.state.apply_snapshot(s);
        }
        while let Some(reply) = self.bridge.try_recv() {
            self.state.apply_reply(reply);
        }
        self.state.settle(SystemTime::now());
    }

    /// 一覧にあるか。Dockerの一覧を取れていないときは`None`。
    fn listed(&self, has: &dyn Fn(&DockerSummary) -> bool) -> Option<bool> {
        match self.state.selected_docker()? {
            DockerState::Ready(s) => Some(has(s)),
            DockerState::Unavailable { .. } => None,
        }
    }

    /// 削除を送り、（処理中の表示が続いた時間、押せる行が残っていた時間）を返す。
    fn delete(
        &mut self,
        key: &str,
        action: PendingAction,
        has: &dyn Fn(&DockerSummary) -> bool,
    ) -> (Duration, Duration) {
        let limit = Instant::now() + Duration::from_secs(20);
        while self.listed(has) != Some(true) {
            assert!(Instant::now() < limit, "{key} is not listed");
            self.frame();
        }
        let request = self.state.start_pending(action);
        self.bridge.send(request);
        let start = Instant::now();
        let mut idle_from = None;
        while self.listed(has) != Some(false) {
            assert!(start.elapsed() < Duration::from_secs(30), "{key} stays");
            if !self.state.busy_ops.contains(key) {
                idle_from.get_or_insert_with(Instant::now);
            }
            self.frame();
        }
        let stale = idle_from.map_or(Duration::ZERO, |t| t.elapsed());
        let busy = start.elapsed() - stale;
        // 印は返事を受けるまで外れない。行が先に消えても、削除が成功したかを返事で確かめる。
        while self.state.busy_ops.contains(key) {
            assert!(start.elapsed() < Duration::from_secs(30), "{key} no reply");
            self.frame();
        }
        assert_eq!(self.state.toasts.iter().find(|t| !t.info), None);
        (busy, stale)
    }
}

#[test]
#[ignore = "実機の colima と動いているデーモンが要る"]
fn a_deleted_row_stays_busy_until_it_leaves_the_list() {
    let had_image = !docker(&["images", "-q", IMAGE]).is_empty();
    if !had_image {
        docker(&["pull", "-q", IMAGE]);
    }
    let mut gui = Gui::new();
    let mut worst = Duration::ZERO;
    for round in 1..=5 {
        let name = format!("wk-lag-{}-{round}", std::process::id());
        let tag = format!("{name}:latest");
        let exited = docker(&["create", "--name", &format!("{name}-a"), IMAGE, "true"]);
        let running = docker(&[
            "run",
            "-d",
            "--name",
            &format!("{name}-b"),
            IMAGE,
            "sleep",
            "600",
        ]);
        docker(&["volume", "create", &name]);
        docker(&["tag", IMAGE, &tag]);

        let container = |id: &str, force| PendingAction::Container {
            profile: PROFILE.into(),
            id: id.into(),
            force,
        };
        let image = PendingAction::Image {
            profile: PROFILE.into(),
            id: tag.clone(),
            force: false,
            in_use: false,
            size: 0,
        };
        let volume = PendingAction::Volume {
            profile: PROFILE.into(),
            name: name.clone(),
            size: None,
        };
        let has_container = |id: &str| {
            let id = id.to_string();
            move |s: &DockerSummary| s.containers.iter().any(|c| c.id == id)
        };
        let results = [
            (
                "container (stopped)",
                gui.delete(&exited, container(&exited, false), &has_container(&exited)),
            ),
            (
                "container (running)",
                gui.delete(
                    &running,
                    container(&running, true),
                    &has_container(&running),
                ),
            ),
            (
                "image",
                gui.delete(&image_key(&tag), image, &|s| {
                    s.images.iter().any(|i| i.repo_tags.contains(&tag))
                }),
            ),
            (
                "volume",
                gui.delete(&volume_key(&name), volume, &|s| {
                    s.volumes.iter().any(|v| v.name == name)
                }),
            ),
        ];
        for (what, (busy, stale)) in results {
            println!(
                "LAG {round} {what}: busy {} ms, stale {} ms",
                busy.as_millis(),
                stale.as_millis()
            );
            worst = worst.max(stale);
        }
    }
    if !had_image {
        docker(&["rmi", IMAGE]);
    }
    assert_eq!(worst, Duration::ZERO, "a deleted row looked usable");
}
