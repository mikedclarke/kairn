use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context as _, Result};
use gpui::{AppContext, Context, Edges, Entity, SharedString, Task, WeakEntity, Window, px};
use gpui_terminal::{TerminalConfig, TerminalView};
use gpui_component::WindowExt as _;
use parking_lot::Mutex;
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};

use kairn_core::settings::{HostApp, SshHost};
use crate::theme::KairnThemeExt as _;
use crate::workspace::Workspace;

pub const TERM_FONT_SIZE: f32 = 13.0;
const SCROLLBACK_LINES: usize = 10_000;

#[derive(Clone, Debug, PartialEq)]
pub enum SessionKind {
    Local,
    Ssh(SshHost),
    /// A saved launch shortcut: a command in its own session, on this
    /// machine (`host: None`) or on an SSH host.
    App { host: Option<SshHost>, app: HostApp },
}

impl SessionKind {
    /// Whether the session runs on another machine (shows the SSH chip).
    pub fn is_remote(&self) -> bool {
        matches!(
            self,
            SessionKind::Ssh(_) | SessionKind::App { host: Some(_), .. }
        )
    }
}

pub struct Session {
    pub id: u64,
    pub kind: SessionKind,
    pub display_name: SharedString,
    /// Latest OSC title from the shell (cwd/command on most setups).
    pub title: SharedString,
    /// Cached busy state, polled by the workspace activity timer; renders read
    /// this field rather than probing the PTY per frame.
    pub busy: bool,
    pub view: Entity<TerminalView>,
    master: Arc<Mutex<Box<dyn MasterPty + Send>>>,
    killer: Box<dyn ChildKiller + Send + Sync>,
    _exit_task: Task<()>,
    shell_pid: Option<u32>,
}

impl Session {
    /// A local session is busy when the PTY's foreground process group is not
    /// the shell itself (i.e. a command is running). SSH sessions count as
    /// busy while connected: the remote foreground process isn't visible here.
    pub fn is_busy(&self) -> bool {
        match &self.kind {
            SessionKind::Ssh(_) | SessionKind::App { host: Some(_), .. } => true,
            SessionKind::Local | SessionKind::App { host: None, .. } => {
                let leader = self.master.lock().process_group_leader();
                match (leader, self.shell_pid) {
                    (Some(leader), Some(pid)) => leader > 0 && leader as u32 != pid,
                    _ => false,
                }
            }
        }
    }

    pub fn label(&self) -> SharedString {
        if self.title.is_empty() {
            self.display_name.clone()
        } else {
            format!("{} · {}", self.display_name, self.title).into()
        }
    }

    /// Signal the child; the background wait removes the session after it exits.
    pub fn terminate(&mut self) {
        let _ = self.killer.kill();
    }
}

fn shell_command(kind: &SessionKind) -> (CommandBuilder, SharedString) {
    match kind {
        SessionKind::Local => {
            let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
            let name: SharedString = PathBuf::from(&shell)
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "shell".into())
                .into();
            let mut cmd = CommandBuilder::new(shell);
            cmd.arg("-l");
            (cmd, name)
        }
        SessionKind::Ssh(host) => {
            let args = host.command_args();
            let mut cmd = CommandBuilder::new(&args[0]);
            cmd.args(&args[1..]);
            (cmd, host.name.clone().into())
        }
        SessionKind::App { host: None, app } => {
            // An interactive login shell (`-i -l`) so the command sees the
            // same PATH a typed command would (rc files, not just profiles),
            // with an exec tail so the pane drops to a shell when the app
            // exits instead of dying.
            let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
            let mut cmd = CommandBuilder::new(&shell);
            cmd.args([
                "-i",
                "-l",
                "-c",
                &format!("{}; exec {} -il", app.command, sq(&shell)),
            ]);
            (cmd, app.display_name().into())
        }
        SessionKind::App { host: Some(host), app } => {
            // `-t` allocates the remote TTY an interactive app needs; the
            // remote command re-wraps in the user's login shell for the same
            // PATH and exec-tail reasons as the local arm.
            let mut args = vec!["ssh".to_string(), "-t".to_string()];
            if let Some(port) = host.port {
                args.push("-p".to_string());
                args.push(port.to_string());
            }
            args.push(host.target.clone());
            args.push(format!(
                "exec $SHELL -il -c {}",
                sq(&format!("{}; exec $SHELL -il", app.command))
            ));
            let mut cmd = CommandBuilder::new(&args[0]);
            cmd.args(&args[1..]);
            let name = format!("{} · {}", host.name, app.display_name());
            (cmd, name.into())
        }
    }
}

/// Single-quote a string for a POSIX shell (`'` becomes `'\''`), so a saved
/// command travels into the wrapping shell verbatim.
fn sq(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// The keyboard's way into the terminal. The library's own writer types a
/// newline and an end-of-file into the terminal when it is dropped, which a
/// quitting app would do to every running program, so on Unix this is a plain
/// copy of the descriptor. The programs still end at quit: the kernel hangs
/// up a session once the last descriptor on its terminal closes.
#[cfg(unix)]
fn pty_writer(master: &(dyn MasterPty + Send)) -> Result<Box<dyn std::io::Write + Send>> {
    let fd = master.as_raw_fd().context("the PTY has no descriptor")?;
    // SAFETY: `master` owns the descriptor and is borrowed for the whole call.
    let copy = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) }.try_clone_to_owned()?;
    Ok(Box::new(std::fs::File::from(copy)))
}

#[cfg(not(unix))]
fn pty_writer(master: &(dyn MasterPty + Send)) -> Result<Box<dyn std::io::Write + Send>> {
    master.take_writer()
}

pub fn spawn(
    id: u64,
    kind: SessionKind,
    workspace: WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Result<Session> {
    let (term_colors, mono_font) = {
        let t = cx.kairn();
        (t.term_colors.clone(), t.mono_font.to_string())
    };
    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .context("failed to open PTY")?;

    let (mut cmd, display_name) = shell_command(&kind);
    cmd.env("TERM", "xterm-256color");
    cmd.env("COLORTERM", "truecolor");
    if let Some(home) = std::env::var_os("HOME") {
        cmd.cwd(home);
    }

    let mut child = pair
        .slave
        .spawn_command(cmd)
        .context("failed to spawn command in PTY")?;
    let shell_pid = child.process_id();
    drop(pair.slave);

    let writer = pty_writer(&*pair.master).context("PTY writer")?;
    let reader = pair.master.try_clone_reader().context("PTY reader")?;
    let master = Arc::new(Mutex::new(pair.master));
    let killer = child.clone_killer();

    let config = TerminalConfig {
        font_family: mono_font,
        font_size: px(TERM_FONT_SIZE),
        cols: 80,
        rows: 24,
        scrollback: SCROLLBACK_LINES,
        line_height_multiplier: 1.0,
        padding: Edges {
            top: px(12.0),
            right: px(14.0),
            bottom: px(12.0),
            left: px(14.0),
        },
        colors: term_colors,
    };

    let resize_master = master.clone();
    let title_workspace = workspace.clone();
    let clipboard_workspace = workspace.clone();

    let view = cx.new(|cx| {
        let terminal = TerminalView::new(writer, reader, config, window, cx);
        let focus = terminal.focus_handle().clone();
        let clipboard = crate::terminal_clipboard::TerminalClipboard::new(move |window, cx| {
            clipboard_workspace.upgrade().is_some_and(|workspace| workspace.read(cx).session_visible(id))
                && window.is_window_active() && focus.is_focused(window)
        });
        terminal
            .with_input_error_callback(|window, cx, error| {
                window.push_notification(error.to_string(), cx);
            })
            .with_resize_callback(move |cols, rows| {
                if let Err(e) = resize_master.lock().resize(PtySize {
                    cols: cols as u16,
                    rows: rows as u16,
                    pixel_width: 0,
                    pixel_height: 0,
                }) {
                    eprintln!("PTY resize failed: {e}");
                }
            })
            .with_title_callback(move |_window, cx, title| {
                let title = title.to_string();
                let _ = title_workspace.update(cx, |ws, cx| {
                    ws.set_session_title(id, title.into(), cx);
                });
            })
            .with_clipboard_store_callback(move |window, cx, text| {
                clipboard.store(text, window, cx);
            })
    });

    let (exit_tx, exit_rx) = futures::channel::oneshot::channel();
    std::thread::spawn(move || {
        let _ = exit_tx.send(child.wait());
    });
    let exit_task = cx.spawn_in(window, async move |_, cx| {
        if let Ok(result) = exit_rx.await {
            if let Err(error) = result {
                eprintln!("kairn: could not reap terminal process: {error}");
            }
            let _ = workspace.update_in(cx, |ws, window, cx| {
                ws.handle_session_exit(id, window, cx);
            });
        }
    });

    Ok(Session {
        busy: kind.is_remote(),
        id,
        kind,
        display_name,
        title: SharedString::default(),
        view,
        master,
        killer,
        _exit_task: exit_task,
        shell_pid,
    })
}

#[cfg(test)]
impl Session {
    /// A session with a terminal on screen and no program behind it.
    pub(crate) fn idle(id: u64, window: &mut Window, cx: &mut Context<Workspace>) -> Self {
        #[derive(Debug)]
        struct NoChild;
        impl ChildKiller for NoChild {
            fn kill(&mut self) -> std::io::Result<()> {
                Ok(())
            }
            fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
                Box::new(NoChild)
            }
        }
        let pair = native_pty_system().openpty(PtySize::default()).unwrap();
        let config = TerminalConfig::default();
        Session {
            id,
            kind: SessionKind::Local,
            display_name: "idle".into(),
            title: SharedString::default(),
            busy: false,
            view: cx.new(|cx| {
                TerminalView::new(std::io::sink(), std::io::empty(), config, window, cx)
            }),
            master: Arc::new(Mutex::new(pair.master)),
            killer: Box::new(NoChild),
            _exit_task: Task::ready(()),
            shell_pid: None,
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::{Read as _, Write as _};
    use std::os::unix::fs::OpenOptionsExt as _;

    #[test]
    fn dropping_the_writer_types_nothing_into_the_terminal() {
        let pair = native_pty_system().openpty(PtySize::default()).unwrap();
        let mut slave = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(pair.master.tty_name().unwrap())
            .unwrap();
        let mut writer = pty_writer(&*pair.master).unwrap();
        writer.write_all(b"ls\n").unwrap();
        let mut typed = [0u8; 8];
        assert_eq!(slave.read(&mut typed).unwrap(), 3, "typing still arrives");
        drop(writer);
        let got = slave.read(&mut typed);
        assert_eq!(got.unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    }
}
