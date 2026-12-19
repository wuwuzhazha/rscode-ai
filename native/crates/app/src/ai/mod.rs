pub mod acp;
pub mod agents;
pub mod bridge;
pub mod config;
pub mod mcp;
pub mod openai;
pub mod services;
pub mod tasks;
pub mod tools;
pub mod worktree;

use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// Cancels a running turn: an HTTP stream or a spawned agent/tool process.
#[derive(Clone, Default)]
pub struct CancelHandle {
    cancelled: Arc<AtomicBool>,
    pid: Arc<Mutex<Option<u32>>>,
}

impl CancelHandle {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    pub fn set_pid(&self, pid: Option<u32>) {
        *self.pid.lock().unwrap() = pid;
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
        if let Some(pid) = *self.pid.lock().unwrap() {
            kill_process_tree(pid);
        }
    }
}

/// A command for a helper process that must not open a console window on Windows.
pub fn hidden_command(program: &str) -> Command {
    let mut command = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

pub fn kill_process_tree(pid: u32) {
    #[cfg(windows)]
    {
        let _ = hidden_command("taskkill").args(["/PID", &pid.to_string(), "/T", "/F"]).status();
    }
    #[cfg(unix)]
    {
        // SAFETY: kill takes a pid and a signal number and does not dereference pointers.
        unsafe {
            libc::kill(pid as i32, libc::SIGKILL);
        }
    }
}