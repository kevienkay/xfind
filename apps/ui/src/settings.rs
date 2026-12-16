use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use super::{cli_binary, control, hotkey, FastFind, Hotkey};
use crate::appearance;
use crate::settings;
use fastfind_app::config::{self, Config};
use fastfind_app::lock::VolumeLock;
use fastfind_app::paths::{content_dir, indexed_volumes, native_dir, volume_dir};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::div;
use gpui_kit::prelude::*;
use gpui_kit::{AppContext, Context, Entity, Window};

pub struct Root {
    pub path: PathBuf,
    pub content: String,
}

pub struct Settings {
    pub roots: Vec<Root>,
    pub excludes: Vec<String>,
    pub hotkey: Entity<InputState>,
    pub following: bool,
    pub busy: bool,
    pub message: Option<String>,
    pub failed: bool,
}

impl Settings {
    pub fn new(
        db: &Path,
        shortcut: &str,
        window: &mut Window,
        cx: &mut Context<super::FastFind>,
    ) -> Self {
        let cfg = Config::load(db);
        let hotkey = cx.new(|cx| InputState::new(window, cx).placeholder("cmd+shift+space"));
        hotkey.update(cx, |input, cx| input.set_value(shortcut, window, cx));
        Self {
            roots: Vec::new(),
            excludes: cfg.exclude,
            hotkey,
            following: cfg.content_interval != Some(0),
            busy: false,
            message: Some("Loading index status…".into()),
            failed: false,
        }
    }
}

pub fn roots(db: &Path) -> Vec<Root> {
    indexed_volumes(db)
        .into_iter()
        .map(|(dir, path)| {
            let cdir = content_dir(&dir);
            let content = if !cdir.join("tantivy/meta.json").exists() {
                "File contents have not been indexed".to_string()
            } else {
                match fastfind_content::StateTable::load(&cdir.join(fastfind_content::STATE_FILE)) {
                    Ok(state) => {
                        let counts = state.counts();
                        let mut message = format!(
                            "{} files indexed · {} pending · {} skipped · {} failed",
                            super::num(counts[2] as u64),
                            counts[0] + counts[1],
                            counts[3],
                            counts[4]
                        );
                        if cdir.join("content-follow-problem").exists() {
                            message.push_str(" · automatic updates need attention");
                        }
                        message
                    }
                    Err(_) => {
                        "Content status unavailable. Rebuild file contents to recover.".into()
                    }
                }
            };
            Root { path, content }
        })
        .collect()
}

pub enum Event {
    Progress(String),
    Finished(Result<Vec<Root>, String>),
}

/// Every maintenance job runs with the daemon stopped and exclusive volume locks
/// released. CLI commands acquire those locks again before modifying an index.
pub struct Job {
    pub roots: Vec<PathBuf>,
    pub rebuild: bool,
    pub content: bool,
}

impl Job {
    pub fn run(
        self,
        bin: &Path,
        db: &Path,
        tx: &async_channel::Sender<Event>,
    ) -> Result<Vec<Root>, String> {
        let _ = tx.send_blocking(Event::Progress("Preparing the index…".into()));
        fastfind_app::ipc::shutdown(db).map_err(|e| e.to_string())?;
        // Shutdown acknowledges the request before writer threads finish. The
        // locks, rather than the socket disappearing, prove the writers stopped.
        let deadline = Instant::now() + Duration::from_secs(30);
        let existing = indexed_volumes(db);
        loop {
            let mut claims = Vec::new();
            for (dir, _) in &existing {
                match VolumeLock::acquire(&native_dir(dir)) {
                    Ok(lock) => claims.push(lock),
                    Err(_) => break,
                }
            }
            if claims.len() == existing.len() {
                break;
            }
            if Instant::now() >= deadline {
                return Err(
                    "The index is still busy. Try again when indexing has finished.".into(),
                );
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        for root in self.roots {
            if !root.is_dir() {
                return Err(format!(
                    "{} is unavailable. Reconnect the disk and try again.",
                    root.display()
                ));
            }
            let rebuild_content = self.content
                || (self.rebuild
                    && content_dir(&volume_dir(db, &root))
                        .join("tantivy/meta.json")
                        .exists());
            if self.rebuild {
                let _ = tx.send_blocking(Event::Progress(format!("Indexing {}…", root.display())));
                run(bin, db, "index", &root)?;
            }
            if rebuild_content {
                let _ = tx.send_blocking(Event::Progress(format!(
                    "Reading file contents in {}…",
                    root.display()
                )));
                run(bin, db, "content", &root)?;
            }
        }
        Ok(roots(db))
    }
}

fn run(bin: &Path, db: &Path, command: &str, root: &Path) -> Result<(), String> {
    let mut cmd = Command::new(bin);
    cmd.arg(command).arg(root).arg("--db").arg(db);
    if command == "content" {
        cmd.arg("--yes");
    }
    let output = cmd
        .output()
        .map_err(|e| format!("Could not start indexing: {e}"))?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let reason = stderr
            .lines()
            .rev()
            .find(|line| !line.is_empty())
            .unwrap_or("Indexing did not finish");
        Err(reason.to_string())
    }
}

pub fn check_root(db: &Path, selected: &Path) -> Result<PathBuf, String> {
    let root = selected
        .canonicalize()
        .map_err(|e| format!("Cannot open this folder: {e}"))?;
    for (dir, indexed) in indexed_volumes(db) {
        if root.starts_with(&indexed) || indexed.starts_with(&root) {
            return Err(format!(
                "This folder overlaps the existing index at {}.",
                indexed.display()
            ));
        }
        if dir == volume_dir(db, &root) {
            return Err(
                "This folder conflicts with an existing index name. Choose another folder.".into(),
            );
        }
    }
    Ok(root)
}

pub fn remove_exclude(db: &Path, value: &str) -> Result<(), String> {
    let file = config::path(db);
    let text = std::fs::read_to_string(&file).map_err(|e| e.to_string())?;
    let out: String = text
        .split_inclusive('\n')
        .filter(|line| {
            let parsed = Config::parse(line);
            parsed.exclude.first().is_none_or(|entry| entry != value)
        })
        .collect();
    std::fs::write(file, out).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removing_one_exclusion_preserves_other_settings_and_comments() {
        let db = std::env::temp_dir().join(format!("ff-settings-exclude-{}", std::process::id()));
        std::fs::create_dir_all(&db).unwrap();
        std::fs::write(config::path(&db), "# my folders\nhotkey = \"cmd+alt+k\"\nexclude = \"/work/a\"\nexclude = \"/work/ab\"\nsave-interval = 600\n").unwrap();
        remove_exclude(&db, "/work/a").unwrap();
        let text = std::fs::read_to_string(config::path(&db)).unwrap();
        assert!(text.starts_with("# my folders\n"));
        let cfg = Config::parse(&text);
        assert_eq!(cfg.exclude, ["/work/ab"]);
        assert_eq!(cfg.hotkey.as_deref(), Some("cmd+alt+k"));
        assert_eq!(cfg.save_interval, Some(600));
        std::fs::remove_dir_all(db).unwrap();
    }
}

impl FastFind {
    pub(super) fn change_appearance(
        &mut self,
        value: config::Appearance,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.settings.as_ref().is_some_and(|s| s.busy) {
            return;
        }
        if let Err(error) = config::set(&self.db, "theme", value.as_str()) {
            self.settings_error(error, cx);
            return;
        }
        appearance::apply(value, Some(window), cx);
        cx.notify();
    }

    pub(super) fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings.is_some() {
            if !self.settings.as_ref().is_some_and(|s| s.busy) {
                self.settings = None;
                self.focus_input(window, cx);
            }
            cx.notify();
            return;
        }
        let cfg = fastfind_app::config::Config::load(&self.db);
        let shortcut = self
            .hotkey_handle
            .as_ref()
            .map(|key| key.spec().to_string())
            .or(cfg.hotkey)
            .unwrap_or_else(|| hotkey::default_spec().to_string());
        self.settings = Some(settings::Settings::new(&self.db, &shortcut, window, cx));
        let db = self.db.clone();
        let (tx, rx) = async_channel::bounded(1);
        std::thread::spawn(move || {
            let _ = tx.send_blocking(settings::roots(&db));
        });
        cx.spawn(async move |this, cx| {
            if let Ok(roots) = rx.recv().await {
                let _ = this.update(cx, |this, cx| {
                    if let Some(settings) = this.settings.as_mut().filter(|s| !s.busy) {
                        settings.roots = roots;
                        settings.message = None;
                        cx.notify();
                    }
                });
            }
        })
        .detach();
        cx.notify();
    }

    fn settings_error(&mut self, error: String, cx: &mut Context<Self>) {
        if let Some(settings) = self.settings.as_mut() {
            settings.message = Some(error);
            settings.failed = true;
        }
        cx.notify();
    }

    fn start_settings_job(&mut self, job: settings::Job, cx: &mut Context<Self>) {
        let Some(settings) = self.settings.as_mut().filter(|s| !s.busy) else {
            return;
        };
        let bin = match cli_binary() {
            Ok(bin) => bin,
            Err(e) => {
                self.settings_error(e, cx);
                return;
            }
        };
        settings.busy = true;
        settings.failed = false;
        settings.message = Some("Preparing the index…".into());
        self.connection_revision += 1;
        self.query_revision += 1;
        self.conn = None;
        self.pending = None;
        self.searching = false;
        self.clear_results();
        let db = self.db.clone();
        let (tx, rx) = async_channel::unbounded();
        std::thread::spawn(move || {
            let result = job.run(&bin, &db, &tx);
            let _ = tx.send_blocking(settings::Event::Finished(result));
        });
        cx.spawn(async move |this, cx| {
            while let Ok(event) = rx.recv().await {
                let finished = matches!(event, settings::Event::Finished(_));
                let _ = this.update(cx, |this, cx| {
                    let Some(settings) = this.settings.as_mut() else {
                        return;
                    };
                    match event {
                        settings::Event::Progress(message) => settings.message = Some(message),
                        settings::Event::Finished(result) => {
                            settings.busy = false;
                            settings.excludes =
                                fastfind_app::config::Config::load(&this.db).exclude;
                            match result {
                                Ok(roots) => {
                                    settings.roots = roots;
                                    settings.message =
                                        Some("Changes applied. The index is ready.".into());
                                    settings.failed = false;
                                }
                                Err(error) => {
                                    settings.message = Some(error);
                                    settings.failed = true;
                                }
                            }
                            this.reconnect(cx);
                        }
                    }
                    cx.notify();
                });
                if finished {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    fn pick_folder(&mut self, exclude: bool, cx: &mut Context<Self>) {
        if self.settings.as_ref().is_none_or(|s| s.busy) {
            return;
        }
        let picker = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(
                if exclude {
                    "Exclude folder"
                } else {
                    "Index folder"
                }
                .into(),
            ),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = picker.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this.settings.as_ref().is_none_or(|s| s.busy) {
                    return;
                }
                if exclude {
                    if fastfind_app::paths::indexed_volumes(&this.db).iter().any(|(_, root)| root.starts_with(&path)) {
                        this.settings_error("Choose a subfolder. This exclusion would remove an entire indexed folder.".into(), cx);
                        return;
                    }

                    if let Err(e) =
                        fastfind_app::config::set(&this.db, "exclude", &path.to_string_lossy())
                    {
                        this.settings_error(e, cx);
                        return;
                    }
                    let roots = fastfind_app::paths::indexed_volumes(&this.db)
                        .into_iter()
                        .map(|(_, root)| root)
                        .collect();
                    this.start_settings_job(
                        settings::Job {
                            roots,
                            rebuild: true,
                            content: false,
                        },
                        cx,
                    );
                } else {
                    match settings::check_root(&this.db, &path) {
                        Ok(root) => this.start_settings_job(
                            settings::Job {
                                roots: vec![root],
                                rebuild: true,
                                content: false,
                            },
                            cx,
                        ),
                        Err(e) => this.settings_error(e, cx),
                    }
                }
            });
        })
        .detach();
    }

    fn remove_exclusion(&mut self, path: &str, cx: &mut Context<Self>) {
        if self.settings.as_ref().is_none_or(|s| s.busy) {
            return;
        }
        if let Err(e) = settings::remove_exclude(&self.db, path) {
            self.settings_error(e, cx);
            return;
        }
        let roots = fastfind_app::paths::indexed_volumes(&self.db)
            .into_iter()
            .map(|(_, root)| root)
            .collect();
        self.start_settings_job(
            settings::Job {
                roots,
                rebuild: true,
                content: false,
            },
            cx,
        );
    }

    fn save_preferences(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(settings) = self.settings.as_ref().filter(|s| !s.busy) else {
            return;
        };
        let shortcut = settings.hotkey.read(cx).value().trim().to_string();
        let old = fastfind_app::config::Config::load(&self.db);
        let interval = if settings.following {
            old.content_interval
                .filter(|seconds| *seconds > 0)
                .unwrap_or(30)
        } else {
            0
        };
        let interval = interval.to_string();
        let old_shortcut = self
            .hotkey_handle
            .as_ref()
            .map(|key| key.spec().to_string())
            .or(old.hotkey)
            .unwrap_or_else(|| hotkey::default_spec().to_string());
        let changed = match self.hotkey_handle.as_mut() {
            Some(hotkey) => hotkey.set_spec(&shortcut),
            None => Hotkey::install(&shortcut).map(|hotkey| {
                let presses = hotkey.presses();
                let handle = window.window_handle();
                cx.spawn(async move |this, cx| {
                    while presses.recv().await.is_ok() {
                        if handle
                            .update(cx, |_, window, cx| {
                                this.update(cx, |this, cx| this.toggle(window, cx))
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                })
                .detach();
                self.hotkey_handle = Some(hotkey);
            }),
        };
        if let Err(e) = changed {
            self.settings_error(e, cx);
            return;
        }
        if let Err(e) = fastfind_app::config::set(&self.db, "hotkey", &shortcut) {
            if let Some(hotkey) = self.hotkey_handle.as_mut() {
                let _ = hotkey.set_spec(&old_shortcut);
            }
            self.settings_error(e, cx);
            return;
        }
        self.hotkey = self.hotkey_handle.as_ref().map(Hotkey::label);
        if let Err(e) = fastfind_app::config::set(&self.db, "content-interval", &interval) {
            self.settings_error(e, cx);
            return;
        }
        self.start_settings_job(
            settings::Job {
                roots: Vec::new(),
                rebuild: false,
                content: false,
            },
            cx,
        );
    }

    pub(super) fn render_settings(&self, cx: &mut Context<Self>) -> gpui_kit::AnyElement {
        let palette = appearance::palette(cx);
        let settings = self.settings.as_ref().unwrap();
        let busy = settings.busy;
        let mut roots = div().flex().flex_col().gap_2();
        for (index, root) in settings.roots.iter().enumerate() {
            let rebuild_root = root.path.clone();
            let content_root = root.path.clone();
            roots = roots.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_3()
                    .rounded_md()
                    .bg(palette.surface)
                    .child(div().text_sm().child(root.path.display().to_string()))
                    .child(
                        div()
                            .text_xs()
                            .text_color(palette.muted)
                            .child(root.content.clone()),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .mt_1()
                            .child(
                                control(("rebuild-root", index), "Rebuild index", busy, palette)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.start_settings_job(
                                            settings::Job {
                                                roots: vec![rebuild_root.clone()],
                                                rebuild: true,
                                                content: false,
                                            },
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                control(
                                    ("content-root", index),
                                    "Index file contents",
                                    busy,
                                    palette,
                                )
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.start_settings_job(
                                            settings::Job {
                                                roots: vec![content_root.clone()],
                                                rebuild: false,
                                                content: true,
                                            },
                                            cx,
                                        );
                                    },
                                )),
                            ),
                    ),
            );
        }
        if settings.roots.is_empty() {
            roots = roots.child(
                div()
                    .text_sm()
                    .text_color(palette.muted)
                    .child("No folders indexed yet."),
            );
        }
        let mut excludes = div().flex().flex_col().gap_2();
        for (index, path) in settings.excludes.iter().enumerate() {
            let path = path.clone();
            excludes = excludes.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().min_w_0().text_sm().child(path.clone()))
                    .child(
                        control(("remove-exclude", index), "Remove", busy, palette).on_click(
                            cx.listener(move |this, _, _, cx| this.remove_exclusion(&path, cx)),
                        ),
                    ),
            );
        }
        let message = settings.message.clone();
        div()
            .id("settings-page")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p_4()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(div().text_lg().child("Settings"))
                    .child(
                        control("settings-back", "Back to search", busy, palette).on_click(
                            cx.listener(|this, _, window, cx| this.open_settings(window, cx)),
                        ),
                    ),
            )
            .children(message.map(|message| {
                div()
                    .text_sm()
                    .text_color(if settings.failed {
                        palette.danger
                    } else {
                        palette.muted
                    })
                    .child(message)
            }))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child("Appearance"),
                    )
                    .child(
                        div().flex().gap_2().children(
                            [
                                ("theme-system", "System", config::Appearance::System),
                                ("theme-light", "Light", config::Appearance::Light),
                                ("theme-dark", "Dark", config::Appearance::Dark),
                            ]
                            .into_iter()
                            .map(|(id, label, value)| {
                                control(id, label, busy, palette)
                                    .when(appearance::preference(cx) == value, |d| {
                                        d.bg(palette.selected).text_color(palette.accent)
                                    })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.change_appearance(value, window, cx)
                                    }))
                            }),
                        ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(palette.muted)
                            .child("Changes apply immediately and are saved automatically."),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child("Indexed folders"),
                    )
                    .child(roots)
                    .child(
                        control("add-root", "Add folder…", busy, palette)
                            .on_click(cx.listener(|this, _, _, cx| this.pick_folder(false, cx))),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child("Excluded folders"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(palette.muted)
                            .child("Adding or removing an exclusion rebuilds your indexes."),
                    )
                    .child(excludes)
                    .child(
                        control("add-exclude", "Exclude folder…", busy, palette)
                            .on_click(cx.listener(|this, _, _, cx| this.pick_folder(true, cx))),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(div().text_sm().child("Global shortcut"))
                    .child(Input::new(&settings.hotkey).disabled(busy))
                    .child(div().text_xs().text_color(palette.muted).child(
                        "For example, cmd+alt+k on Mac or ctrl+shift+space on Windows and Linux.",
                    ))
                    .child(
                        control(
                            "content-follow",
                            if settings.following {
                                "✓ Automatically update file contents"
                            } else {
                                "Automatically update file contents"
                            },
                            busy,
                            palette,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(settings) = this.settings.as_mut().filter(|s| !s.busy) {
                                settings.following = !settings.following;
                            }
                            cx.notify();
                        })),
                    )
                    .child(
                        control("save-preferences", "Save preferences", busy, palette).on_click(
                            cx.listener(|this, _, window, cx| this.save_preferences(window, cx)),
                        ),
                    ),
            )
            .into_any_element()
    }
}
