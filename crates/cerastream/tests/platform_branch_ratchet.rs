//! Architecture ratchet: platform decisions must migrate out of engine assembly
//! into the HAL. Test-only items and the platform boundary are exempt.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

const PLATFORM_BRANCHES: &[&str] = &["HardwareKind::Rk3588", "PlatformProfile::Rk3588"];

/// Remove only the item gated by each attribute, preserving production code
/// after an out-of-line module or a gated import.
fn without_test_items(source: &str) -> String {
    let mut remaining = source;
    let mut production = String::new();
    while let Some(start) = remaining.find("#[cfg(test)]") {
        production.push_str(&remaining[..start]);
        remaining = &remaining[start + "#[cfg(test)]".len()..];
        let mut depth = 0usize;
        let mut quoted = false;
        let mut escaped = false;
        let mut end = remaining.len();
        for (index, ch) in remaining.char_indices() {
            if quoted {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    quoted = false;
                }
                continue;
            }
            match ch {
                '"' => quoted = true,
                '{' => depth += 1,
                '}' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        end = index + 1;
                        break;
                    }
                }
                ';' if depth == 0 => {
                    end = index + 1;
                    break;
                }
                _ => {}
            }
        }
        // Keep line breaks so reported line numbers match the source file.
        production.extend(remaining[..end].chars().filter(|&ch| ch == '\n'));
        remaining = &remaining[end..];
    }
    production.push_str(remaining);
    production
}

/// One-based source line of every platform branch, once per match.
fn branch_lines(source: &str) -> Vec<usize> {
    without_test_items(source)
        .lines()
        .enumerate()
        .flat_map(|(index, line)| {
            let hits: usize = PLATFORM_BRANCHES
                .iter()
                .map(|needle| line.matches(needle).count())
                .sum();
            std::iter::repeat_n(index + 1, hits)
        })
        .collect()
}

fn branch_count(source: &str) -> usize {
    branch_lines(source).len()
}

fn collect_counts(dir: &Path, root: &Path, counts: &mut BTreeMap<String, Vec<usize>>) {
    for entry in fs::read_dir(dir).unwrap_or_else(|error| panic!("read {dir:?}: {error}")) {
        let path = entry.expect("engine source entry").path();
        if path.file_name().is_some_and(|name| name == "tests") {
            continue;
        }
        if path.is_dir() {
            collect_counts(&path, root, counts);
        } else if path.extension().is_some_and(|ext| ext == "rs")
            && !path
                .file_name()
                .is_some_and(|name| name == "hardware.rs" || name == "platform_plan.rs")
        {
            let source =
                fs::read_to_string(&path).unwrap_or_else(|error| panic!("read {path:?}: {error}"));
            let lines = branch_lines(&source);
            if !lines.is_empty() {
                let label = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                counts.insert(label, lines);
            }
        }
    }
}

#[test]
fn platform_branch_ratchet_limits_rk3588_decisions_in_engine_assembly() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/engine");
    let mut counts = BTreeMap::new();
    collect_counts(&root, &root, &mut counts);
    let offenders: Vec<String> = counts
        .iter()
        .flat_map(|(file, lines)| lines.iter().map(move |line| format!("{file}:{line}")))
        .collect();
    println!("RK3588 branches: {}; {offenders:#?}", offenders.len());
    assert_eq!(
        offenders.len(),
        0,
        "engine assembly must not branch on RK3588; ask the platform plan \
         (engine/platform_plan.rs) instead:\n{}",
        offenders.join("\n")
    );
}

#[test]
fn a_branch_after_a_gated_out_of_line_module_is_counted() {
    assert_eq!(
        branch_count(
            "#[cfg(test)]\n#[path = \"tests.rs\"] mod tests;\n\
             fn production() { let _ = HardwareKind::Rk3588; }"
        ),
        1
    );
}

#[test]
fn a_branch_after_a_gated_single_line_import_is_counted() {
    assert_eq!(
        branch_count(
            "#[cfg(test)] use HardwareKind::Rk3588;\n\
             fn production() { let _ = PlatformProfile::Rk3588; }"
        ),
        1
    );
}

#[test]
fn branches_inside_a_gated_inline_module_are_excluded() {
    assert_eq!(
        branch_count(
            "#[cfg(test)] mod x { fn test() { \
             let _ = HardwareKind::Rk3588; let _ = PlatformProfile::Rk3588; } }\n\
             fn production() {}"
        ),
        0
    );
}

#[test]
fn a_reported_line_matches_the_source_after_a_removed_test_module() {
    assert_eq!(
        branch_lines(
            "#[cfg(test)]\nmod tests {\n    fn t() {}\n}\n\
             fn production() { let _ = HardwareKind::Rk3588; }"
        ),
        vec![5]
    );
}
