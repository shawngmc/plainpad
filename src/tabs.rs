//! Tabs, windows and documents: opening, saving, closing, and moving tabs between windows.

use super::*;

impl App {
    // ---------------------------------------------------------------- tabs & documents

    pub(crate) fn tab(&self) -> &Tab {
        &self.win.tabs[self.win.active]
    }

    pub(crate) fn doc_name(&self) -> String {
        self.tab().name()
    }

    pub(crate) fn activate(&mut self, i: usize) {
        if i >= self.win.tabs.len() {
            return;
        }
        if i != self.win.active {
            self.win.status_msg = None;
            // Hidden tabs don't need their layout; free it until they're shown.
            if let Some(t) = self.win.tabs.get_mut(self.win.active) {
                t.view.release_layout();
            }
        }
        self.win.active = i;
        self.win.hover_url = None;
        self.win.drag = if self.win.drag == Drag::Tab { Drag::Tab } else { Drag::None };
        self.win.tabbar.reveal = true;
    }

    /// Opens an empty tab after the current one and switches to it.
    /// Lowest "Untitled N" number not used by an open untitled tab.
    pub(crate) fn next_untitled(&self) -> usize {
        (1..).find(|n| !self.win.tabs.iter().any(|t| t.path.is_none() && t.untitled == *n)).unwrap()
    }

    pub(crate) fn new_tab(&mut self) -> usize {
        let view = View::new(&mut self.gfx.fs, &self.settings.font_family, self.settings.wrap);
        let i = (self.win.active + 1).min(self.win.tabs.len());
        let n = self.next_untitled();
        self.win.tabs.insert(i, Tab::new(view, n));
        self.activate(i);
        i
    }

    /// Opens `path` in a tab: switches to it if already open, reuses an
    /// untouched empty tab, or opens a new one.
    pub(crate) fn open_path(&mut self, path: PathBuf) {
        let canon = std::fs::canonicalize(&path).ok();
        let same = |p: &PathBuf| *p == path || (canon.is_some() && std::fs::canonicalize(p).ok() == canon);
        if let Some(i) = self.win.tabs.iter().position(|t| t.path.as_ref().is_some_and(same)) {
            self.activate(i);
            return;
        }
        self.open_new(path, false);
    }

    pub(crate) fn dialog(&self) -> rfd::FileDialog {
        let mut d = rfd::FileDialog::new();
        if let Some(dir) = self.tab().path.as_ref().and_then(|p| p.parent()).filter(|d| !d.as_os_str().is_empty()) {
            d = d.set_directory(dir);
        }
        if let Some(w) = &self.win.window {
            d = d.set_parent(&**w);
        }
        d
    }

    pub(crate) fn open_dialog(&mut self) {
        for p in self.dialog().set_title("Open").pick_files().unwrap_or_default() {
            self.open_path(p);
        }
    }

    /// Saves the active tab (asking for a name if it has none). `then`
    /// continues a close or exit once the save is done.
    pub(crate) fn save(&mut self, then: Option<Pending>) -> jobs::Saving {
        match self.tab().path.clone() {
            // If the file changed on disk meanwhile, ask before overwriting it.
            Some(p) if self.confirm_overwrite() => self.save_to(p, then),
            Some(_) => jobs::Saving::Failed,
            None => self.save_as(then),
        }
    }

    pub(crate) fn save_as(&mut self, then: Option<Pending>) -> jobs::Saving {
        let name = self.tab().path.as_ref().map_or("Untitled.txt".into(), |_| self.doc_name());
        match self.dialog().set_title("Save As").set_file_name(name).save_file() {
            Some(p) => self.save_to(p, then),
            None => jobs::Saving::Failed,
        }
    }

    pub(crate) fn rename(&mut self) {
        if self.busy(self.tab().id) {
            return;
        }
        let Some(old) = self.tab().path.clone().filter(|p| p.exists()) else {
            self.save_as(None);
            return;
        };
        let Some(new) = self.dialog().set_title("Rename").set_file_name(self.doc_name()).save_file() else {
            return;
        };
        if new == old {
            return;
        }
        match std::fs::rename(&old, &new) {
            Ok(()) => {
                self.win.tabs[self.win.active].disk = safety::stamp(&new);
                self.win.tabs[self.win.active].path = Some(new);
                self.win.status_msg = Some(format!("Renamed to {}", self.doc_name()));
            }
            Err(e) => self.win.status_msg = Some(format!("Could not rename: {e}")),
        }
    }

    pub(crate) fn print(&mut self) {
        if self.opening(self.tab().id).is_some() {
            return;
        }
        let title = self.doc_name();
        let doc = &self.win.tabs[self.win.active].view.doc;
        let line = |i: usize| doc.line(i).into_owned();
        let job = print::Job {
            lines: doc.len_lines(),
            line: &line,
            family: &self.settings.font_family,
            font_pt: self.settings.font_pt,
        };
        // A throwaway glyph cache: print-resolution glyphs would otherwise bloat the screen cache.
        let mut cache = cosmic_text::SwashCache::new();
        let r = print::print(&mut self.gfx.fs, &mut cache, &job, &title);
        self.win.status_msg = Some(r.unwrap_or_else(|e| e));
        crate::mem::trim(); // page rasters and PDF buffers
    }

    /// Asks whether to save the active tab, then continues with `then`.
    pub(crate) fn ask_save(&mut self, then: Pending) {
        self.win.prompt = Some(Prompt::save(format!("Do you want to save changes to {}?", self.doc_name())));
        self.win.pending = Some(then);
        self.win.prompt_tab = Some(self.win.tabs[self.win.active].id);
    }

    /// Clears every pending "Don't Save" and "closing" mark, abandoning a close or exit.
    pub(crate) fn abandon_close(&mut self) {
        for t in self.win.tabs.iter_mut().chain(self.others.iter_mut().flat_map(|w| w.tabs.iter_mut())) {
            t.discard = false;
            t.closing = false;
        }
        self.win.keep_tab = None;
    }

    /// Removes tab `i` from the current window and returns it. If that empties
    /// the window, it gets a fresh tab, and if other windows exist it closes.
    pub(crate) fn take_tab(&mut self, i: usize) -> Tab {
        let t = self.win.tabs.remove(i);
        if self.win.tabs.is_empty() {
            let view = View::new(&mut self.gfx.fs, &self.settings.font_family, self.settings.wrap);
            self.win.tabs.push(Tab::new(view, 1));
            self.win.close = !self.others.is_empty();
        }
        let a = if i < self.win.active { self.win.active - 1 } else { self.win.active.min(self.win.tabs.len() - 1) };
        self.win.active = usize::MAX; // force activate() to treat this as a switch
        self.activate(a);
        t
    }

    /// Closes tab `i`, first asking to save it unless `force`. Returns true if it closed.
    pub(crate) fn close_tab(&mut self, i: usize, force: bool) -> bool {
        if self.saving(self.win.tabs[i].id) {
            self.win.status_msg = Some(format!("Wait for {} to finish saving", self.win.tabs[i].name()));
            return false;
        }
        if !force && self.win.tabs[i].is_dirty() {
            self.activate(i);
            self.ask_save(Pending::Close(self.win.tabs[i].id));
            return false;
        }
        drop(self.take_tab(i));
        crate::mem::trim();
        true
    }

    /// Makes `others[k]` the current window (the old current one goes into `others`).
    pub(crate) fn swap_to(&mut self, k: usize) {
        std::mem::swap(&mut self.win, &mut self.others[k]);
        self.gfx.set_ui_scale(self.win.scale);
    }

    /// Makes the window with this id current. Returns false if it isn't one of ours.
    pub(crate) fn focus_win(&mut self, id: WindowId) -> bool {
        if self.win.id() == Some(id) {
            return true;
        }
        match self.others.iter().position(|w| w.id() == Some(id)) {
            Some(k) => {
                self.swap_to(k);
                true
            }
            None => false,
        }
    }

    /// Quits once every modified tab in every window has been saved or
    /// discarded, asking about each in turn (switching windows as needed).
    pub(crate) fn request_exit(&mut self) {
        if !self.saves_finished() {
            return; // asked again when they have
        }
        if self.win.tabs.iter().all(|t| !t.needs_save())
            && let Some(k) = self.others.iter().position(|w| w.tabs.iter().any(Tab::needs_save))
        {
            self.swap_to(k);
            if let Some(w) = &self.win.window {
                w.focus_window();
            }
        }
        match self.win.tabs.iter().position(Tab::needs_save) {
            Some(i) => {
                self.activate(i);
                self.ask_save(Pending::Exit);
            }
            None => self.exit = true,
        }
    }

    /// Closes the current window once its modified tabs are saved or discarded.
    /// Closing the last window quits.
    pub(crate) fn request_close_window(&mut self) {
        if let Some(t) = self.win.tabs.iter().find(|t| self.saving(t.id)) {
            self.win.status_msg = Some(format!("Wait for {} to finish saving", t.name()));
            return;
        }
        match self.win.tabs.iter().position(Tab::needs_save) {
            Some(i) => {
                self.activate(i);
                self.ask_save(Pending::CloseWindow);
            }
            None if self.others.is_empty() => self.exit = true,
            None => self.win.close = true,
        }
    }

    /// Opens a Ctrl+clicked link, first warning about it if it may be disguised.
    pub(crate) fn open_link(&mut self, text: &str) {
        let info = linkcheck::analyze(text);
        if info.suspicious() {
            let mut lines = vec!["Warning: this link may be disguised as a different address.".to_string()];
            lines.extend(info.warnings.iter().map(|w| format!("• {w}")));
            lines.push(format!("It really goes to: {}", info.target));
            self.win.prompt = Some(Prompt::link(lines));
            self.win.pending = Some(Pending::OpenLink(info.target));
        } else if let Err(e) = launch::open_url(&info.target) {
            self.win.status_msg = Some(e);
        }
    }

    pub(crate) fn choose(&mut self, c: Choice) {
        self.win.prompt = None;
        // The crash-recovery summary: any dismissal restores the work (so Escape
        // can't drop it); "Open List as a Tab" also adds the reference list.
        if !self.recovery_items.is_empty() {
            self.finish_recovery(c == Choice::RecoverList);
            return;
        }
        let Some(pending) = self.win.pending.take() else { return };
        if self.choose_disk(c, &pending) {
            return;
        }
        if pending == Pending::About {
            if c == Choice::CopyDetails {
                self.copy_about();
            }
            return;
        }
        if let Pending::OpenLarge(path) = pending {
            if c == Choice::Open {
                self.open_new(path, true);
            }
            return;
        }
        if let Pending::OpenLink(url) = pending {
            if c == Choice::Open
                && let Err(e) = launch::open_url(&url)
            {
                self.win.status_msg = Some(e);
            }
            return;
        }
        // Act on the tab the prompt was about, wherever it is now. If it has gone
        // (moved to another window), give up rather than act on a different tab.
        let Some(i) = self.win.prompt_tab.take().and_then(|id| self.win.tab_pos(id)) else {
            return self.abandon_close();
        };
        self.activate(i);
        match c {
            // Recovery choices are handled above, before any pending close/exit.
            Choice::Open
            | Choice::Reload
            | Choice::Keep
            | Choice::Overwrite
            | Choice::RecoverOk
            | Choice::RecoverList
            | Choice::CopyDetails
            | Choice::Close => {}
            // A failed or cancelled save stops the close or exit, like Cancel. A save
            // running in the background carries on with it once it's done.
            Choice::Save => match self.save(Some(pending.clone())) {
                jobs::Saving::Done => self.continue_pending(pending),
                jobs::Saving::Failed => self.abandon_close(),
                jobs::Saving::Started => {}
            },
            Choice::Discard => {
                self.win.tabs[i].discard = true;
                self.continue_pending(pending);
            }
            Choice::Cancel => self.abandon_close(),
        }
    }

    /// Carries on with a close or exit after a tab was saved or discarded.
    pub(crate) fn continue_pending(&mut self, pending: Pending) {
        match pending {
            Pending::Close(id) => {
                if let Some(i) = self.win.tab_pos(id) {
                    self.close_tab(i, true);
                }
            }
            Pending::CloseWindow => self.request_close_window(),
            Pending::Exit => self.request_exit(),
            Pending::CloseMarked => self.close_marked(),
            Pending::OpenLink(_)
            | Pending::Reload(_)
            | Pending::Overwrite(_)
            | Pending::OpenLarge(_)
            | Pending::About => {}
        }
    }

    /// Whether a dragged tab is far enough outside the tab bar to detach it.
    pub(crate) fn tab_drag_outside(&self) -> bool {
        let (p, s, tabs) = (self.win.mouse, self.win.scale, self.win.layout.tabs);
        let size = self.win.window.as_ref().map(|w| w.inner_size()).unwrap_or_default();
        p.1 < tabs.y - 20.0 * s || p.1 > tabs.bottom() + 40.0 * s || p.0 < 0.0 || p.0 > size.width as f32
    }

    /// Moves tab `i` of the current window into `others[k]`. `at` is a point in
    /// that window's pixels: dropped on its tab bar, the tab goes in there.
    pub(crate) fn move_tab_to(&mut self, i: usize, k: usize, at: Option<(f32, f32)>) {
        let tab = self.take_tab(i);
        let w = &mut self.others[k];
        let pos = match at.and_then(|p| w.tabbar.hit(p)) {
            Some(TabHit::Tab(j) | TabHit::Close(j)) => j,
            _ => w.tabs.len(),
        };
        w.tabs.insert(pos, tab);
        w.active = pos;
        w.tabbar.reveal = true;
        w.redraw_later();
        if let Some(win) = &w.window {
            win.focus_window();
        }
    }

    /// Finishes dragging a tab (X11, Windows, macOS). Dropped well outside the
    /// tab bar, it moves into the window under the pointer, or into a new window there.
    pub(crate) fn finish_tab_drag(&mut self) {
        if !self.tab_drag_outside() {
            return;
        }
        let (p, s) = (self.win.mouse, self.win.scale);
        let size = self.win.window.as_ref().map(|w| w.inner_size()).unwrap_or_default();
        let screen = self.win.screen_rect().map(|r| (r.x + p.0, r.y + p.1));
        let target = screen.and_then(|sp| {
            self.others
                .iter()
                .position(|w| !w.modal() && w.screen_rect().is_some_and(|r| r.contains(sp)))
                .map(|k| (k, sp))
        });
        if let Some((k, (sx, sy))) = target {
            let local = self.others[k].screen_rect().map(|r| (sx - r.x, sy - r.y));
            self.move_tab_to(self.win.active, k, local);
        } else if self.win.tabs.len() > 1 {
            let tab = self.take_tab(self.win.active);
            // Put the new window so the pointer sits over its first tab.
            let pos = screen.map(|(x, y)| PhysicalPosition::new((x - 60.0 * s) as i32, (y - 40.0 * s) as i32));
            self.spawn = Some(Spawn { tab, pos, size });
        }
    }

    /// Starts a Wayland drag-and-drop for the active tab, if on Wayland and
    /// the tab has somewhere to go. Returns true if it started.
    pub(crate) fn start_wl_drag(&mut self) -> bool {
        let movable = self.win.tabs.len() > 1 || !self.others.is_empty();
        let (Some(wl), Some(id)) = (&mut self.wl, self.win.id()) else { return false };
        if !movable || self.win.wl_surface == 0 || !wl.start(self.win.wl_surface as *mut std::ffi::c_void) {
            return false;
        }
        self.wl_src = Some((id, self.win.active));
        self.win.drag = Drag::None;
        true
    }

    /// Handles the end of a Wayland tab drag.
    pub(crate) fn finish_wl_drag(&mut self, outcome: wayland::Outcome) {
        let Some((src, i)) = self.wl_src.take() else { return };
        if !self.focus_win(src) || i >= self.win.tabs.len() {
            return;
        }
        self.win.needs_redraw = true;
        match outcome {
            wayland::Outcome::Dropped { surface, x, y } => {
                if let Some(k) = self.others.iter().position(|w| w.wl_surface == surface && !w.modal()) {
                    let sc = self.others[k].scale;
                    self.move_tab_to(i, k, Some((x as f32 * sc, y as f32 * sc)));
                    return;
                }
                // Dropped back on its own window: over the tab bar cancels, elsewhere detaches.
                let p = (x as f32 * self.win.scale, y as f32 * self.win.scale);
                if surface != self.win.wl_surface || self.win.layout.tabs.contains(p) {
                    return;
                }
            }
            wayland::Outcome::Elsewhere => {}
        }
        if self.win.tabs.len() > 1 {
            let size = self.win.window.as_ref().map(|w| w.inner_size()).unwrap_or_default();
            let tab = self.take_tab(i);
            self.spawn = Some(Spawn { tab, pos: None, size });
        }
    }

    /// Creates an OS window for `win`.
    pub(crate) fn open_window(
        &mut self,
        el: &ActiveEventLoop,
        win: &mut Win,
        pos: Option<PhysicalPosition<i32>>,
        size: Option<PhysicalSize<u32>>,
    ) {
        let mut attrs = Window::default_attributes().with_title(APP).with_min_inner_size(LogicalSize::new(320, 200));
        attrs = match size {
            Some(sz) => attrs.with_inner_size(sz),
            None => attrs.with_inner_size(LogicalSize::new(self.settings.win_w.max(320), self.settings.win_h.max(200))),
        };
        if let Some(p) = pos {
            attrs = attrs.with_position(p);
        }
        let w = Rc::new(el.create_window(attrs).expect("failed to create window"));
        w.set_ime_allowed(true);
        win.scale = w.scale_factor() as f32;
        self.theme = if w.theme() == Some(winit::window::Theme::Dark) { Theme::DARK } else { Theme::LIGHT };
        if let Ok(h) = w.window_handle()
            && let RawWindowHandle::Wayland(wh) = h.as_raw()
        {
            win.wl_surface = wh.surface.as_ptr() as usize;
        }
        if self.wl.is_none()
            && let Ok(d) = w.display_handle()
            && let RawDisplayHandle::Wayland(dh) = d.as_raw()
        {
            let proxy = self.proxy.clone();
            self.wl = wayland::Wayland::new(dh.display.as_ptr(), move || {
                let _ = proxy.send_event(UserEvent::Wake);
            });
        }
        // On Wayland, our own presenter (much less memory); softbuffer otherwise.
        win.fb = match (&self.wl, win.wl_surface) {
            (Some(wl), s) if s != 0 => wl.framebuffer(s as *mut std::ffi::c_void),
            _ => None,
        };
        if win.fb.is_none() {
            let ctx = softbuffer::Context::new(w.clone()).expect("failed to create graphics context");
            win.surface = Some(softbuffer::Surface::new(&ctx, w.clone()).expect("failed to create surface"));
        }
        win.window = Some(w.clone());
        win.tabbar.reveal = true;
        w.request_redraw();
    }
}
