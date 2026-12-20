use std::io::{self, BufRead, IsTerminal, Write};

use fountaindive::{
    control::{CommandOutcome, ControlError, ControlHandle, SessionEvent, SessionState},
    daemon::IpcRequest,
    host::{Host, IpcHost},
    ui_copy::*,
};
use tokio::sync::mpsc;

use super::Error;

// A pending Tokio stdin read can keep runtime shutdown waiting for Enter
// after Stop or double-Escape. The console reader owns no session resources.
fn console() -> io::Result<mpsc::Receiver<io::Result<String>>> {
    let (tx, rx) = mpsc::channel(8);
    std::thread::Builder::new()
        .name("fountaindive-stdin".into())
        .spawn(move || {
            for line in io::stdin().lock().lines() {
                let failed = line.is_err();
                if tx.blocking_send(line).is_err() || failed {
                    break;
                }
            }
        })?;
    Ok(rx)
}

fn show(state: SessionState) {
    let text = match state {
        SessionState::Ready => STATUS_READY,
        SessionState::Listening => STATUS_LISTENING,
        SessionState::Running => STATUS_RUNNING,
        SessionState::Paused => STATUS_PAUSED,
        SessionState::Editing => STATUS_EDITING,
        SessionState::Reviewing => STATUS_REVIEWING,
        SessionState::Terminated => STATUS_TERMINATED,
    };
    eprintln!("{text}");
}

pub async fn run(control: &ControlHandle, prompt: Option<String>) -> Result<(), Error> {
    let mut events = control.events().await?;
    let interactive = io::stdin().is_terminal();
    let mut lines = console()?;
    let state = control.status().await?.state;
    let mut eof = false;
    let mut writing = false;
    let mut failed = false;
    let mut pending = false;
    eprintln!("Type a command, /resume or quit. {HINT_DOUBLE_ESC}.");
    show(state);
    if state == SessionState::Terminated {
        return Ok(());
    }
    if let Some(text) = prompt {
        control.command(text).await?;
        pending = matches!(
            control.status().await?.state,
            SessionState::Running | SessionState::Reviewing
        );
    }
    // Drain a command already accepted from stdin or --prompt. Continuous
    // voice input alone must never keep a closed terminal session running.
    while !eof || pending {
        tokio::select! {
            biased;
            event = events.recv() => match event? {
                SessionEvent::State(state) => {
                    if writing {
                        println!();
                        writing = false;
                    }
                    show(state);
                    if state == SessionState::Terminated {
                        break;
                    }
                    if !matches!(state, SessionState::Running | SessionState::Reviewing) {
                        pending = false;
                    }
                }
                SessionEvent::Text(delta) => {
                    let mut stdout = io::stdout().lock();
                    stdout.write_all(delta.as_bytes())?;
                    stdout.flush()?;
                    writing = true;
                }
                // Local patch: an error ends the task, never the program; the
                // Dock app runs without a terminal and must stay open.
                SessionEvent::Error(reason) => {
                    eprintln!("{reason}");
                    failed = true;
                }
            },
            line = lines.recv(), if !eof => {
                let Some(line) = line else {
                    eof = true;
                    continue;
                };
                let line = line?;
                let text = line.trim();
                if text.is_empty() {
                    continue;
                }
                if text.eq_ignore_ascii_case("quit") || matches!(text, "/quit" | "/stop") {
                    // The operator has already seen any recoverable error.
                    if interactive {
                        failed = false;
                    }
                    break;
                }
                let reconnect = text == "/reconnect";
                let resume = text == "/resume";
                let result = if reconnect {
                    control.reconnect_monitor().await
                } else if resume {
                    control.resume().await
                } else {
                    control.command(line).await
                };
                match result {
                    Ok(()) => {
                        if reconnect {
                            eprintln!("Physical input monitor reconnected. Press or move on desktop, then run /resume.");
                        } else {
                            if !resume {
                                pending = matches!(control.status().await?.state, SessionState::Running | SessionState::Reviewing);
                            }
                            failed = false;
                        }
                    }
                    // Local patch: never fatal; the Dock app must stay open.
                    Err(ControlError::Blocked(_)) => {
                        failed = true;
                        eprintln!("Use /reconnect if the monitor disconnected, /resume after a pause, or finish the current review.");
                    }
                    Err(ControlError::Desktop(e)) => {
                        failed = true;
                        eprintln!("{e}. Use /reconnect after restoring physical input.");
                    }
                    Err(error) => return Err(error.into()),
                }
            }
        }
    }
    if writing {
        println!();
    }
    if failed {
        return Err("The command did not finish.".into());
    }
    Ok(())
}

/// IPC v2 returns a terminal acknowledgement per prompt. Closing the console
/// detaches without stopping the resident session.
pub async fn attached(host: &IpcHost, prompt: Option<String>) -> Result<(), Error> {
    let mut lines = console()?;
    let mut first = prompt;
    show(host.status().await?.state);
    loop {
        let line = match first.take() {
            Some(prompt) => prompt,
            None => match lines.recv().await {
                Some(line) => line?,
                None => return Ok(()),
            },
        };
        match line.trim() {
            "" => continue,
            "/quit" => return Ok(()),
            text if text.eq_ignore_ascii_case("quit") => return Ok(()),
            "/stop" => return Ok(host.stop().await?),
            "/pause" => host.pause().await?,
            "/resume" => host.resume().await?,
            "/reconnect" => return Err("Reconnect the monitor at the resident desktop".into()),
            _ => match host.command(IpcRequest::Prompt { text: line }).await? {
                Some(CommandOutcome::Failed) => return Err("Command failed".into()),
                Some(CommandOutcome::Cancelled | CommandOutcome::Stopped) => {
                    return Err("Command cancelled".into());
                }
                Some(CommandOutcome::Planned) => eprintln!("Planned"),
                Some(CommandOutcome::AppliedUnverified) => {
                    eprintln!("Applied without verification")
                }
                Some(CommandOutcome::Completed) | None => {}
            },
        }
        show(host.status().await?.state);
    }
}
