use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

use super::{
    check_index_writers, cli_binary, control, hotkey, Hotkey, WingFind, SERVICE_START_TIMEOUT,
};
use crate::appearance;
use crate::i18n::{self, t, tf, Key};
use crate::settings;
use fastfind_app::config::{self, Config};
use fastfind_app::lock::LockError;
use fastfind_app::paths::{content_dir, indexed_volumes, volume_dir};
use fastfind_app::process::background_command;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::menu::DropdownMenu;
use gpui_kit::div;
use gpui_kit::prelude::*;
use gpui_kit::{px, AppContext, Context, Entity, Window};

const LANGUAGE_WIDTH: f32 = 184.;

pub struct Root {
    pub path: PathBuf,
    pub content: String,
}

/// One row of the language menu. `None` is "follow the system"; `Some(index)`
/// is `Language::ALL[index]`. The index rather than the enum so the action
/// stays plain data for the menu dispatcher.
#[derive(Clone, PartialEq, Debug, serde::Deserialize, schemars::JsonSchema, gpui_kit::Action)]
#[action(namespace = fastfind)]
pub struct SetLanguage {
    pub language: Option<usize>,
}

impl SetLanguage {
    /// The language this row stands for, or `None` if the index is not one
    /// this build knows.
    pub fn pick(&self) -> Option<Option<i18n::Language>> {
        match self.language {
            None => Some(None),
            Some(index) => i18n::Language::ALL.get(index).copied().map(Some),
        }
    }
}

pub struct Settings {
    pub roots: Vec<Root>,
    pub visible: bool,
    indexed_folders_first: bool,
    pub back_focus: gpui_kit::FocusHandle,
    pub scroll: gpui_kit::ScrollHandle,
    pub excludes: Vec<String>,
    pub hotkey: Entity<InputState>,
    pub following: bool,
    pub busy: bool,
    pub message: Option<String>,
    pub failed: bool,
    pub cancel: Option<Arc<AtomicBool>>,
    pub retry_job: Option<Job>,
    /// `None` means "follow the system language"; `Some` is an explicit pick.
    pub language: Option<i18n::Language>,
}

impl Settings {
    pub fn new(
        db: &Path,
        shortcut: &str,
        window: &mut Window,
        cx: &mut Context<super::WingFind>,
    ) -> Self {
        let cfg = Config::load(db);
        let hotkey = cx.new(|cx| InputState::new(window, cx).placeholder("cmd+shift+space"));
        hotkey.update(cx, |input, cx| input.set_value(shortcut, window, cx));
        Self {
            roots: Vec::new(),
            visible: true,
            indexed_folders_first: false,
            back_focus: cx.focus_handle(),
            scroll: gpui_kit::ScrollHandle::new(),
            excludes: cfg.exclude,
            hotkey,
            following: cfg.content_interval != Some(0),
            busy: false,
            message: Some(t(Key::LoadingIndexStatus).into()),
            failed: false,
            cancel: None,
            retry_job: None,
            language: cfg.language.as_deref().and_then(i18n::Language::from_code),
        }
    }
}

pub fn roots(db: &Path) -> Vec<Root> {
    indexed_volumes(db)
        .into_iter()
        .map(|(dir, path)| {
            let cdir = content_dir(&dir);
            let content = if !cdir.join("tantivy/meta.json").exists() {
                t(Key::ContentNotIndexedShort).to_string()
            } else {
                match fastfind_content::StateTable::load(&cdir.join(fastfind_content::STATE_FILE)) {
                    Ok(state) => {
                        let counts = state.counts();
                        let mut message = tf(
                            Key::ContentCounts,
                            &[
                                &super::num(counts[2] as u64),
                                &(counts[0] + counts[1]).to_string(),
                                &counts[3].to_string(),
                                &counts[4].to_string(),
                            ],
                        );
                        if cdir.join("content-follow-problem").exists() {
                            message.push_str(t(Key::AutoUpdatesAttention));
                        }
                        message
                    }
                    Err(_) => t(Key::ContentStatusUnavailable).to_string(),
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
#[derive(Clone, Debug)]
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
        cancel: &AtomicBool,
    ) -> Result<Vec<Root>, String> {
        let _ = tx.send_blocking(Event::Progress(t(Key::PreparingIndex).into()));
        stop_index_service(db, cancel)?;
        for root in self.roots {
            if !root.is_dir() {
                return Err(tf(Key::RootUnavailable, &[&root.display().to_string()]));
            }
            let rebuild_content = self.content
                || (self.rebuild
                    && content_dir(&volume_dir(db, &root))
                        .join("tantivy/meta.json")
                        .exists());
            if self.rebuild {
                let _ = tx.send_blocking(Event::Progress(tf(
                    Key::ProgressIndexingRoot,
                    &[&root.display().to_string()],
                )));
                run(bin, db, "index", &root, tx, cancel)?;
            }
            if rebuild_content {
                let _ = tx.send_blocking(Event::Progress(tf(
                    Key::ProgressReadingRoot,
                    &[&root.display().to_string()],
                )));
                run(bin, db, "content", &root, tx, cancel)?;
            }
        }
        Ok(roots(db))
    }
}

fn stop_index_service(db: &Path, cancel: &AtomicBool) -> Result<(), String> {
    let mut deadline = Instant::now() + SERVICE_START_TIMEOUT;
    let mut stopping = false;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(crate::job_process::cancelled().into());
        }
        // A daemon resuming a large index has a writer lock before its socket
        // exists. Request shutdown once it listens, then wait for lock release.
        if !stopping {
            stopping = fastfind_app::ipc::request_shutdown(db).map_err(|e| e.to_string())?;
            if stopping {
                deadline = Instant::now() + Duration::from_secs(30);
            }
        }
        match check_index_writers(db) {
            Ok(()) => return Ok(()),
            Err(LockError::Busy { .. }) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(LockError::Busy { .. }) => return Err(t(Key::IndexBusy).into()),
            Err(e) => return Err(e.to_string()),
        }
    }
}

fn run(
    bin: &Path,
    db: &Path,
    command: &str,
    root: &Path,
    tx: &async_channel::Sender<Event>,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let mut cmd = background_command(bin);
    if command == "content" {
        cmd.args(crate::first_run::argv_content(db, root));
    } else {
        cmd.arg(command)
            .arg(root)
            .arg("--db")
            .arg(db)
            .arg("--progress");
    }
    let mut reason = String::new();
    let status = crate::job_process::run(&mut cmd, cancel, |line| {
        let message = if let Some(p) = crate::first_run::parse_progress(line) {
            Some(tf(
                Key::ProgressIndexingCounts,
                &[
                    &root.display().to_string(),
                    &super::num(p.files),
                    &super::num(p.dirs),
                ],
            ))
        } else if let Some(p) = crate::first_run::parse_content_progress(line) {
            Some(tf(
                Key::ProgressReadingCounts,
                &[
                    &super::num(p.considered),
                    &super::num(p.total),
                    &super::num(p.indexed),
                ],
            ))
        } else {
            if !line.trim().is_empty() {
                reason = super::truncate(line, 300);
            }
            None
        };
        message.is_none_or(|message| tx.send_blocking(Event::Progress(message)).is_ok())
    })?;
    if status.success() {
        Ok(())
    } else {
        Err(if reason.is_empty() {
            t(Key::IndexingDidNotFinish).into()
        } else {
            reason
        })
    }
}

pub fn check_root(db: &Path, selected: &Path) -> Result<PathBuf, String> {
    let root = selected
        .canonicalize()
        .map_err(|e| tf(Key::CannotOpenFolder, &[&e.to_string()]))?;
    for (dir, indexed) in indexed_volumes(db) {
        if root.starts_with(&indexed) || indexed.starts_with(&root) {
            return Err(tf(
                Key::FolderOverlapsIndex,
                &[&crate::display_path(&indexed)],
            ));
        }
        if dir == volume_dir(db, &root) {
            return Err(t(Key::FolderNameConflict).into());
        }
    }
    Ok(root)
}

/// Validate the entire batch before stopping the daemon. Two new roots
/// must not overlap or map to the same on-disk directory either.
fn check_roots(db: &Path, paths: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    let mut roots: Vec<PathBuf> = Vec::new();
    for path in paths {
        let root = check_root(db, path)?;
        for other in &roots {
            if root.starts_with(other) || other.starts_with(&root) {
                return Err(tf(Key::FolderOverlapsIndex, &[&crate::display_path(other)]));
            }
            if volume_dir(db, &root) == volume_dir(db, other) {
                return Err(t(Key::FolderNameConflict).into());
            }
        }
        roots.push(root);
    }
    Ok(roots)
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
    #[test]
    fn maintenance_requests_shutdown_when_a_resuming_service_becomes_ready() {
        use fastfind_app::ipc::{self, ServeOptions};
        use fastfind_app::lock::VolumeLock;
        use fastfind_app::paths::{native_dir, write_root};

        let temp = tempfile::tempdir().unwrap();
        let db = temp.path();
        let volume = db.join("volume");
        let native = native_dir(&volume);
        write_root(&volume, db);
        std::fs::write(native.join("snapshot.bin"), []).unwrap();
        let lock = VolumeLock::acquire(&native).unwrap();
        let cancel = AtomicBool::new(false);

        std::thread::scope(|scope| {
            let maintenance = scope.spawn(|| stop_index_service(db, &cancel));
            std::thread::sleep(Duration::from_millis(200));
            assert!(!maintenance.is_finished());
            let server = scope.spawn(move || {
                let _lock = lock;
                ipc::serve_volumes(
                    Vec::new(),
                    db,
                    ServeOptions {
                        idle_exit: Some(Duration::from_secs(4)),
                        on_exit: None,
                    },
                )
                .unwrap();
            });
            let deadline = Instant::now() + Duration::from_secs(3);
            while !maintenance.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            let stopped = maintenance.is_finished();
            cancel.store(true, Ordering::Relaxed);
            assert!(
                stopped,
                "maintenance waited for idle exit instead of shutting down the service"
            );
            maintenance.join().unwrap().unwrap();
            server.join().unwrap();
        });
    }

    #[test]
    fn selected_roots_are_validated_as_a_batch() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("one");
        let b = dir.path().join("two");
        let sub = a.join("child");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir(&b).unwrap();
        let db = dir.path().join("db");
        assert_eq!(super::check_roots(&db, &[a.clone(), b]).unwrap().len(), 2);
        assert!(super::check_roots(&db, &[sub, a]).is_err());
    }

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

    #[test]
    fn a_language_row_names_its_language_and_an_unknown_index_is_ignored() {
        assert_eq!(SetLanguage { language: None }.pick(), Some(None));
        assert_eq!(
            SetLanguage { language: Some(2) }.pick(),
            Some(Some(i18n::Language::ALL[2]))
        );
        // A menu built by an older build with fewer languages must not pick a
        // random one.
        assert_eq!(
            SetLanguage {
                language: Some(999)
            }
            .pick(),
            None
        );
    }
}

impl WingFind {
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

    /// Switch the interface language. Applied immediately rather than on save:
    /// a language picker that needs a second button to take effect is a
    /// picker nobody trusts, and the setting is one key in the file.
    pub(super) fn change_language(
        &mut self,
        value: Option<i18n::Language>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.settings.as_ref().is_some_and(|s| s.busy) {
            return;
        }
        let code = value.map(i18n::Language::code).unwrap_or("system");
        if let Err(error) = config::set(&self.db, "language", code) {
            self.settings_error(error, cx);
            return;
        }
        if let Some(settings) = self.settings.as_mut() {
            settings.language = value;
        }
        i18n::set(value.unwrap_or_else(i18n::detect));
        crate::tray::refresh();
        // The per-folder content summaries were built in the old language on a
        // worker thread; rebuild them so the page does not mix two languages.
        let db = self.db.clone();
        #[cfg(test)]
        {
            if let Some(settings) = self.settings.as_mut().filter(|s| !s.busy) {
                settings.roots = settings::roots(&db);
            }
        }
        #[cfg(not(test))]
        {
            let (tx, rx) = async_channel::bounded(1);
            std::thread::spawn(move || {
                let _ = tx.send_blocking(settings::roots(&db));
            });
            cx.spawn(async move |this, cx| {
                if let Ok(roots) = rx.recv().await {
                    let _ = this.update(cx, |this, cx| {
                        if let Some(settings) = this.settings.as_mut().filter(|s| !s.busy) {
                            settings.roots = roots;
                            cx.notify();
                        }
                    });
                }
            })
            .detach();
        }
        cx.notify();
    }

    /// A pick from the language menu. An index this build does not have is
    /// ignored rather than guessed at.
    pub(super) fn set_language(
        &mut self,
        action: &SetLanguage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(value) = action.pick() {
            self.change_language(value, window, cx);
        }
    }

    pub(super) fn open_content_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.settings_open() {
            self.open_settings(window, cx);
        }
        if let Some(settings) = self.settings.as_mut() {
            settings.indexed_folders_first = true;
        }
    }

    pub(super) fn settings_open(&self) -> bool {
        self.settings
            .as_ref()
            .is_some_and(|settings| settings.visible)
    }

    pub(super) fn settings_job_running(&self) -> bool {
        self.settings.as_ref().is_some_and(|settings| settings.busy)
    }

    pub(super) fn hide_settings(&mut self, cx: &mut Context<Self>) {
        if let Some(settings) = self.settings.as_mut() {
            if settings.busy {
                settings.visible = false;
            } else if settings.visible {
                self.settings = None;
            }
        }
        if let Some(panel) = &self.documents {
            panel.update(cx, |panel, cx| panel.close_changes(cx));
        }
    }

    pub(super) fn close_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.hide_settings(cx);
        self.focus_input(window, cx);
        if self.mode == fastfind_app::SearchMode::FullText {
            self.search(cx);
        }
        cx.notify();
    }

    pub(super) fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings_open() {
            self.close_settings(window, cx);
            return;
        }
        if let Some(settings) = self.settings.as_mut() {
            settings.visible = true;
            window.focus(&settings.back_focus, cx);
            cx.notify();
            return;
        }
        self.ensure_documents(window, cx);
        let cfg = fastfind_app::config::Config::load(&self.db);
        let shortcut = self
            .hotkey_handle
            .as_ref()
            .map(|key| key.spec().to_string())
            .or(cfg.hotkey)
            .unwrap_or_else(|| hotkey::default_spec().to_string());
        self.settings = Some(settings::Settings::new(&self.db, &shortcut, window, cx));
        window.focus(&self.settings.as_ref().unwrap().back_focus, cx);
        let db = self.db.clone();
        // In tests the read happens inline: a background thread waking the
        // GPUI test scheduler from another thread is reported as
        // non-determinism, and the data is a handful of small files.
        #[cfg(test)]
        {
            if let Some(settings) = self.settings.as_mut().filter(|s| !s.busy) {
                settings.roots = settings::roots(&db);
                settings.message = None;
            }
        }
        #[cfg(not(test))]
        {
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
        }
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
        if self.first_run.as_ref().is_some_and(|panel| panel.running) {
            return;
        }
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
        let cancel = Arc::new(AtomicBool::new(false));
        settings.cancel = Some(cancel.clone());
        settings.retry_job = Some(job.clone());
        settings.failed = false;
        settings.message = Some(t(Key::PreparingIndex).into());
        self.connection_revision += 1;
        self.query_revision += 1;
        self.conn = None;
        if let Some(pending) = self.pending.take() {
            pending.close();
        }
        self.query_notice = None;
        self.searching = false;
        self.clear_results();
        let db = self.db.clone();
        let (tx, rx) = async_channel::unbounded();
        std::thread::spawn(move || {
            let result = job.run(&bin, &db, &tx, &cancel);
            let _ = tx.send_blocking(settings::Event::Finished(result));
        });
        cx.spawn(async move |this, cx| {
            while let Ok(event) = rx.recv().await {
                let finished = matches!(event, settings::Event::Finished(_));
                let _ = this.update(cx, |this, cx| this.on_settings_job(event, cx));
                if finished {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    pub(super) fn on_settings_job(&mut self, event: Event, cx: &mut Context<Self>) {
        let Some(settings) = self.settings.as_mut() else {
            return;
        };
        match event {
            Event::Progress(message) => settings.message = Some(message),
            Event::Finished(result) => {
                self.restore_focus = settings.visible;
                settings.busy = false;
                settings.cancel = None;
                settings.excludes = Config::load(&self.db).exclude;
                match result {
                    Ok(roots) => {
                        if !roots.is_empty() {
                            self.first_run = None;
                        }
                        settings.roots = roots;
                        settings.retry_job = None;
                        settings.message = Some(t(Key::ChangesApplied).into());
                        settings.failed = false;
                    }
                    Err(error) => {
                        settings.failed = error != crate::job_process::cancelled();
                        settings.message = Some(error);
                    }
                }
                if !settings.visible && !settings.failed {
                    self.settings = None;
                }
                self.reconnect(cx);
            }
        }
        cx.notify();
    }

    fn pick_folder(&mut self, exclude: bool, cx: &mut Context<Self>) {
        if self.settings.as_ref().is_none_or(|s| s.busy) {
            return;
        }
        let picker = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: false,
            directories: true,
            multiple: !exclude,
            prompt: Some(
                if exclude {
                    t(Key::PickExcludeFolder)
                } else {
                    t(Key::PickIndexFolder)
                }
                .into(),
            ),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = picker.await else {
                return;
            };
            if paths.is_empty() {
                return;
            }
            let path = paths[0].canonicalize().unwrap_or_else(|_| paths[0].clone());
            let _ = this.update(cx, |this, cx| {
                if this.settings.as_ref().is_none_or(|s| s.busy) {
                    return;
                }
                if exclude {
                    if fastfind_app::paths::indexed_volumes(&this.db)
                        .iter()
                        .any(|(_, root)| root.starts_with(&path))
                    {
                        this.settings_error(t(Key::ExclusionTooBroad).into(), cx);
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
                    match settings::check_roots(&this.db, &paths) {
                        Ok(roots) => this.start_settings_job(
                            settings::Job {
                                roots,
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
                    .child(div().text_sm().child(crate::display_path(&root.path)))
                    .child(
                        div()
                            .text_xs()
                            .text_color(palette.muted)
                            .child(root.content.clone()),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_2()
                            .mt_1()
                            .child(
                                control(
                                    ("rebuild-root", index),
                                    t(Key::RebuildIndex),
                                    busy,
                                    palette,
                                )
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.start_settings_job(
                                            settings::Job {
                                                roots: vec![rebuild_root.clone()],
                                                rebuild: true,
                                                content: false,
                                            },
                                            cx,
                                        );
                                    },
                                )),
                            )
                            .child(
                                control(
                                    ("content-root", index),
                                    t(Key::IndexFileContents),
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
                    .child(t(Key::NoFoldersIndexed)),
            );
        }
        let indexed_folders = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_sm()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .child(t(Key::IndexedFolders)),
            )
            .child(roots)
            .child(
                control("add-root", t(Key::AddFolder), busy, palette)
                    .on_click(cx.listener(|this, _, _, cx| this.pick_folder(false, cx))),
            )
            .into_any_element();
        let (indexed_folders_first, indexed_folders_last) = if settings.indexed_folders_first {
            (Some(indexed_folders), None)
        } else {
            (None, Some(indexed_folders))
        };
        let mut excludes = div().flex().flex_col().gap_2();
        for (index, path) in settings.excludes.iter().enumerate() {
            let path = path.clone();
            excludes = excludes.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_sm()
                            .child(crate::display_path(&path)),
                    )
                    .child(
                        control(("remove-exclude", index), t(Key::Remove), busy, palette).on_click(
                            cx.listener(move |this, _, _, cx| this.remove_exclusion(&path, cx)),
                        ),
                    ),
            );
        }
        let message = settings.message.clone();
        let panel_scroll = settings.scroll.clone();
        div()
            .on_children_prepainted(move |_, window, _| {
                crate::controls::reveal_requested(&panel_scroll, window)
            })
            .id("settings-page")
            .track_scroll(&settings.scroll)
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
                    .child(div().text_lg().child(t(Key::SettingsButton)))
                    .child(
                        control("settings-back", t(Key::BackToSearch), false, palette)
                            .track_focus(&settings.back_focus)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.close_settings(window, cx)),
                            ),
                    ),
            )
            .when(busy, |page| {
                page.child(
                    control(
                        "cancel-index-job",
                        t(Key::StopIndexing),
                        settings
                            .cancel
                            .as_ref()
                            .is_some_and(|v| v.load(Ordering::Relaxed)),
                        palette,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(settings) = this.settings.as_mut() {
                            if let Some(cancel) = &settings.cancel {
                                cancel.store(true, Ordering::Relaxed);
                            }
                            settings.message = Some(t(Key::StoppingIndexingReopening).into());
                        }
                        cx.notify();
                    })),
                )
            })
            .when(!busy && settings.retry_job.is_some(), |page| {
                page.child(
                    control("retry-index-job", t(Key::RetryTask), false, palette).on_click(
                        cx.listener(|this, _, _, cx| {
                            if let Some(job) =
                                this.settings.as_ref().and_then(|s| s.retry_job.clone())
                            {
                                this.start_settings_job(job, cx);
                            }
                        }),
                    ),
                )
            })
            .children(message.map(|message| {
                div()
                    .id("maintenance-status")
                    .role(if settings.failed {
                        gpui_kit::Role::Alert
                    } else {
                        gpui_kit::Role::Status
                    })
                    .aria_label(message.clone())
                    .text_sm()
                    .text_color(if settings.failed {
                        palette.danger
                    } else {
                        palette.muted
                    })
                    .child(message)
            }))
            .children(indexed_folders_first)
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap_4()
                    .pb_4()
                    .border_b_1()
                    .border_color(palette.border)
                    .child(
                        div()
                            .w(px(88.))
                            .flex_shrink_0()
                            .pt_1()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child(t(Key::Appearance)),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .items_start()
                            .gap_2()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div().flex().flex_wrap().gap_2().children(
                                    [
                                        (
                                            "theme-system",
                                            t(Key::ThemeSystem),
                                            config::Appearance::System,
                                        ),
                                        (
                                            "theme-light",
                                            t(Key::ThemeLight),
                                            config::Appearance::Light,
                                        ),
                                        ("theme-dark", t(Key::ThemeDark), config::Appearance::Dark),
                                    ]
                                    .into_iter()
                                    .map(
                                        |(id, label, value)| {
                                            control(id, label, busy, palette)
                                                .when(
                                                    appearance::preference(cx) == value,
                                                    |button| {
                                                        button
                                                            .bg(palette.selected)
                                                            .text_color(palette.accent)
                                                    },
                                                )
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        this.change_appearance(value, window, cx)
                                                    },
                                                ))
                                        },
                                    ),
                                ),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(palette.muted)
                                    .child(t(Key::ChangesApplyImmediately)),
                            ),
                    ),
            )
            .child({
                let selected_language = settings.language;
                let current = selected_language
                    .map(i18n::Language::native_name)
                    .unwrap_or_else(|| t(Key::LanguageSystem));
                let current = format!("{current} ▾");
                div()
                    .flex()
                    .items_start()
                    .gap_4()
                    .pb_4()
                    .border_b_1()
                    .border_color(palette.border)
                    .child(
                        div()
                            .w(px(88.))
                            .flex_shrink_0()
                            .pt_1()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child(t(Key::Language)),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .items_start()
                            .gap_2()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div().w(px(LANGUAGE_WIDTH)).child(
                                    control("language-select", &current, busy, palette)
                                        .w(px(LANGUAGE_WIDTH))
                                        .dropdown_menu(move |menu, _, _| {
                                            let mut menu = menu
                                                .accessibility_label(t(Key::Language))
                                                .min_w(px(LANGUAGE_WIDTH))
                                                .max_w(px(LANGUAGE_WIDTH))
                                                .menu_with_check(
                                                    t(Key::LanguageSystem),
                                                    selected_language.is_none(),
                                                    Box::new(SetLanguage { language: None }),
                                                );
                                            for (index, language) in
                                                i18n::Language::ALL.into_iter().enumerate()
                                            {
                                                menu = menu.menu_with_check(
                                                    language.native_name(),
                                                    selected_language == Some(language),
                                                    Box::new(SetLanguage {
                                                        language: Some(index),
                                                    }),
                                                );
                                            }
                                            menu
                                        }),
                                ),
                            ),
                    )
            })
            .children(indexed_folders_last)
            .child(
                div()
                    .pt_4()
                    .border_t_1()
                    .border_color(palette.border)
                    .children(self.documents.clone()),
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
                            .child(t(Key::ExcludedFolders)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(palette.muted)
                            .child(t(Key::ExclusionRebuilds)),
                    )
                    .child(excludes)
                    .child(
                        control("add-exclude", t(Key::ExcludeFolder), busy, palette)
                            .on_click(cx.listener(|this, _, _, cx| this.pick_folder(true, cx))),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(div().text_sm().child(t(Key::GlobalShortcut)))
                    .child(
                        div()
                            .w_full()
                            .max_w(px(320.))
                            .child(Input::new(&settings.hotkey).disabled(busy)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(palette.muted)
                            .child(t(Key::ShortcutExample)),
                    )
                    .child(
                        control(
                            "content-follow",
                            if settings.following {
                                t(Key::AutoUpdateOn)
                            } else {
                                t(Key::AutoUpdateOff)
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
                        control("save-preferences", t(Key::SavePreferences), busy, palette)
                            .on_click(
                                cx.listener(|this, _, window, cx| {
                                    this.save_preferences(window, cx)
                                }),
                            ),
                    ),
            )
            .into_any_element()
    }
}
