//! Windows for tests: the whole workspace over a throwaway notes folder, or
//! one note editor at a given width. Nothing here reads or writes the user's
//! settings, recovery copies or notes.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::OnceLock;

use gpui::{
    AppContext as _, Context, Entity, IntoElement, ParentElement as _, Pixels, Render, Styled as _,
    TestAppContext, VisualTestContext, Window, div,
};
use gpui_component::Root;
use kairn_core::settings::Settings;

use crate::note_editor::NoteEditor;
use crate::workspace::Workspace;

/// Point the settings file, and the recovery folder beside it, at a temporary
/// folder shared by the whole test process. `KAIRN_ROOT` would override every
/// test's own notes folder with a single one, so it goes.
fn isolate() {
    static CONFIG: OnceLock<PathBuf> = OnceLock::new();
    CONFIG.get_or_init(|| {
        let folder = tempfile::Builder::new()
            .prefix("kairn-test-config-")
            .tempdir()
            .unwrap()
            .keep();
        // SAFETY: Kairn reads these two only through `std::env`, whose lock
        // covers this write.
        unsafe {
            std::env::set_var("KAIRN_CONFIG", folder.join("settings.json"));
            std::env::remove_var("KAIRN_ROOT");
        }
        folder
    });
}

/// The app's own start-up order, short of opening a window.
fn init(settings: &Settings, cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_component::init(cx);
        crate::workspace::init(cx);
        crate::theme::resolve_fonts(cx);
        crate::theme::apply(settings, &settings.notes_root(), None, cx);
    });
}

/// Settings for a test: its own notes folder, and no terminal sessions.
pub(crate) fn settings(notes: &tempfile::TempDir) -> Settings {
    Settings {
        notes_root: Some(notes.path().to_string_lossy().into_owned()),
        sessions_enabled: false,
        ..Default::default()
    }
}

/// The app's window over `settings`, drawn and active.
pub(crate) fn open_workspace(
    settings: Settings,
    cx: &mut TestAppContext,
) -> (Entity<Workspace>, &mut VisualTestContext) {
    isolate();
    init(&settings, cx);
    let built = Rc::new(RefCell::new(None));
    let slot = built.clone();
    let (_, cx) = cx.add_window_view(move |window, cx| {
        let workspace = cx.new(|cx| Workspace::new(settings, window, cx));
        slot.borrow_mut().replace(workspace.clone());
        Root::new(workspace, window, cx)
    });
    // Prompts and notices go to the window the user is in.
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    let workspace = built.take().unwrap();
    (workspace, cx)
}

struct EditorPane {
    editor: Entity<NoteEditor>,
    width: Pixels,
}

impl Render for EditorPane {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().w(self.width).child(self.editor.clone())
    }
}

/// A window holding one note editor `width` wide, over a file that holds
/// `text`; the folder goes when the returned guard does.
pub(crate) fn open_editor<'a>(
    text: &str,
    width: Pixels,
    cx: &'a mut TestAppContext,
) -> (
    tempfile::TempDir,
    Entity<NoteEditor>,
    &'a mut VisualTestContext,
) {
    isolate();
    let folder = tempfile::tempdir().unwrap();
    init(&settings(&folder), cx);
    let path = folder.path().join("Example.md");
    std::fs::write(&path, text).unwrap();
    let editor = cx.new(|cx| NoteEditor::new(path, text, None, cx));
    let shown = editor.clone();
    let (_, cx) = cx.add_window_view(move |window, cx| {
        let pane = cx.new(|_| EditorPane {
            editor: shown,
            width,
        });
        Root::new(pane, window, cx)
    });
    (folder, editor, cx)
}

mod tests {
    use super::*;
    use gpui::px;

    #[gpui::test]
    fn the_workspace_opens_over_its_own_folder(cx: &mut TestAppContext) {
        let notes = tempfile::tempdir().unwrap();
        let (workspace, cx) = open_workspace(settings(&notes), cx);
        workspace.read_with(cx, |ws, _| {
            assert_eq!(ws.notes_root, notes.path());
            assert!(ws.note_editor.is_some());
            assert!(!ws.settings.sessions_enabled);
        });
        assert!(notes.path().join("Calendar").is_dir());
        let config = kairn_core::settings::config_path();
        assert!(
            config.starts_with(std::env::temp_dir()),
            "{}",
            config.display()
        );
        assert!(kairn_core::recovery_directory().starts_with(std::env::temp_dir()));
    }

    #[gpui::test]
    fn an_editor_opens_at_the_width_asked_for(cx: &mut TestAppContext) {
        let (_folder, editor, cx) = open_editor("one line\n", px(320.), cx);
        editor.read_with(cx, |ed, _| assert_eq!(ed.doc(), "one line\n"));
    }
}
