// Fixture: #[cfg(test)]-lookalikes and stray braces/semicolons inside comments
// and raw strings MUST NOT be misclassified as test code. Only the one REAL
// #[cfg(test)] module at the bottom is test code.

pub fn describe() -> String {
    // This comment mentions #[cfg(test)] { and } and ; but it is production.
    let doc = r#"
        A raw string literal that literally contains #[cfg(test)]
        and unbalanced braces } } } and semicolons ;;; and quotes ".
        None of this opens a test region or a real brace scope.
    "#;
    let s = "inline string with #[cfg(test)] and { and } and ;";
    let brace_char = '{';
    let semi_char = ';';
    format!("{doc}{s}{brace_char}{semi_char}")
}

pub fn also_production() -> u32 {
    /* block comment with #[cfg(test)] and { } ; inside — still production */
    123
}

#[cfg(test)]
mod real_tests {
    #[test]
    fn it_runs() {
        assert_eq!(super::also_production(), 123);
    }
}
