/// Keep the reporting command alive while a child shell handles input.
/// Replacing it with an interactive shell makes the core clear the OSC
/// status on its next foreground sample, sometimes before the first draw.
pub fn reporter(state: &str) -> Vec<String> {
    vec![
        "sh".into(),
        "-c".into(),
        format!("printf '\\033]7501;state={state}\\033\\\\'; sh; exit $?"),
    ]
}
