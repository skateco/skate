// Helpers for asserting on rendered systemd unit files.

fn directive_keys(unit: &str) -> Vec<String> {
    unit.lines()
        .map(|l| match l.split_once('=') {
            Some((key, _)) => key.to_string(),
            None => l.to_string(),
        })
        .collect()
}

/// Asserts that `rendered` has exactly the lines, sections and directive keys of
/// `template`, ie that no interpolated value added a line or a directive.
pub fn assert_no_injected_directives(rendered: &str, template: &str) {
    assert_eq!(
        rendered.lines().count(),
        template.lines().count(),
        "rendered unit has a different number of lines:\n{}",
        rendered
    );
    assert_eq!(
        directive_keys(rendered),
        directive_keys(template),
        "rendered unit has different directives:\n{}",
        rendered
    );
    assert!(
        // systemd treats an odd number of trailing backslashes as a line continuation
        !rendered
            .lines()
            .any(|l| l.chars().rev().take_while(|c| *c == '\\').count() % 2 == 1),
        "rendered unit has a line continuation:\n{}",
        rendered
    );
}
