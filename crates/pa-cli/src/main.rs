fn main() {
    // Allocator tuning before any thread spawns: the session-load and
    // attach-snapshot phases are large transient bursts, and glibc's
    // per-thread arenas otherwise keep each burst's high-water pages
    // resident for the process lifetime.
    pa_types::memory_release::cap_thread_arenas();
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Claim the pane token before Prime can spawn daemons, tools, or other children.
    if let Some(token) = std::env::var_os("OSC7577_TOKEN") {
        std::env::remove_var("OSC7577_TOKEN");
        if let (true, Ok(token), Ok(executable)) = (
            resume_launch_is_supported(&args) && resume_uses_default_state(),
            token.into_string(),
            std::env::current_exe(),
        ) {
            pa_tui::init_program_resume(token, executable);
        }
    }
    // A fresh top-level invocation sheds an inherited worker identity before
    // any thread exists (edition 2021 makes `remove_var` safe, but it must
    // still run single-threaded): everything but the supervisor-spawned
    // `worker` subcommand.
    if args.first().map(String::as_str) != Some("worker") {
        pa_daemon::worker::strip_inherited_worker_env();
    }
    let code = pa_cli::main_with_runtime(&args, &pa_cli::PrintRuntime);
    // Restore the Windows VT bit before process exit.
    pa_types::platform::console_restore();
    std::process::exit(code);
}

// Restore a regular interactive launch, not one whose flags or state-directory
// overrides could change its permissions or target if omitted. A positional
// launch prompt is deliberately never replayed.
fn resume_launch_is_supported(args: &[String]) -> bool {
    let plain = |arg: &String| !arg.starts_with('-');
    match args {
        [flag]
            if matches!(flag.as_str(), "--resume" | "-r" | "--continue" | "-c")
                || flag.starts_with("--resume=") =>
        {
            true
        }
        [flag, value] if matches!(flag.as_str(), "--resume" | "-r" | "--fork") => plain(value),
        _ => args.iter().all(plain),
    }
}

fn resume_uses_default_state() -> bool {
    const OVERRIDES: [&str; 4] = [
        "PRIME_AGENT_CODING_AGENT_DIR",
        "PRIME_AGENT_CODING_AGENT_SESSION_DIR",
        "PRIME_AGENT_SESSION_DIR",
        "PRIME_AGENT_DAEMON_SOCKET",
    ];
    OVERRIDES.iter().all(|key| std::env::var_os(key).is_none())
}

#[cfg(test)]
mod tests {
    use super::resume_launch_is_supported;

    #[test]
    fn admits_only_session_selectors_and_plain_launch_prompts() {
        for (args, expected) in [
            (&[][..], true),
            (&["say hello"][..], true),
            (&["--fork", "my-chat"][..], true),
            (&["--resume", "/state/my-chat.jsonl"][..], true),
            (&["--resume=/state/my-chat.jsonl"][..], true),
            (&["--resume="][..], true),
            (&["--resume=my-chat", "--no-session"][..], false),
            (&["--resume", "--no-session"][..], false),
            (&["--cwd", "/another/project"][..], false),
            (&["--tools", "read"][..], false),
        ] {
            assert_eq!(
                resume_launch_is_supported(
                    &args.iter().map(ToString::to_string).collect::<Vec<_>>()
                ),
                expected,
                "{args:?}"
            );
        }
    }
}
