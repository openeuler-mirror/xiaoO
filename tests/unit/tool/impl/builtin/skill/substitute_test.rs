use super::*;

#[test]
fn substitute_named_args() {
    let prompt = "Review $target in $format format";
    let result = substitute_arguments(
        prompt,
        &Some("src/main.rs json".into()),
        &["target".into(), "format".into()],
    );
    assert_eq!(result, "Review src/main.rs in json format");
}

#[test]
fn substitute_positional_args() {
    let prompt = "File: $0, Mode: $1";
    let result = substitute_arguments(prompt, &Some("test.rs debug".into()), &[]);
    assert_eq!(result, "File: test.rs, Mode: debug");
}

#[test]
fn substitute_full_arguments() {
    let prompt = "Run with: $ARGUMENTS";
    let result = substitute_arguments(prompt, &Some("--verbose --all".into()), &[]);
    assert_eq!(result, "Run with: --verbose --all");
}

#[test]
fn fallback_append() {
    let prompt = "Do something";
    let result = substitute_arguments(prompt, &Some("extra stuff".into()), &[]);
    assert_eq!(result, "Do something\n\nARGUMENTS: extra stuff");
}

#[test]
fn no_args_returns_prompt_as_is() {
    let prompt = "Do something with $target";
    let result = substitute_arguments(prompt, &None, &["target".into()]);
    assert_eq!(result, prompt);
}

#[test]
fn unmatched_trailing_quote_does_not_panic() {
    // A lone/unmatched opening quote at the end used to make `start` equal
    // `s.len()` while `end` was `s.len() - 1`, panicking on the slice.
    assert_eq!(split_args("\""), Vec::<&str>::new());
    assert_eq!(split_args("a \""), vec!["a"]);
    assert_eq!(split_args(" \""), Vec::<&str>::new());
    assert_eq!(split_args("foo bar \""), vec!["foo", "bar"]);
}

#[test]
fn matched_trailing_quote_is_stripped() {
    assert_eq!(split_args("\"a b\""), vec!["a b"]);
    assert_eq!(split_args("\"a\""), vec!["a"]);
    assert_eq!(split_args("a \"b c\" d"), vec!["a", "b c", "d"]);
}

#[test]
fn named_arg_prefix_does_not_corrupt_longer_placeholder() {
    let prompt = "Use $arg with $a";
    let result = substitute_arguments(prompt, &Some("one two".into()), &["a".into(), "arg".into()]);
    assert_eq!(result, "Use two with one");
}

#[test]
fn named_placeholder_respects_name_boundary() {
    let prompt = "Use $targeting and $target";
    let result = substitute_arguments(prompt, &Some("value".into()), &["target".into()]);
    assert_eq!(result, "Use $targeting and value");
}

#[test]
fn substituted_values_are_not_reparsed_for_placeholders() {
    let prompt = "File: $0, Backup: $1";
    let result = substitute_arguments(prompt, &Some("$1 backup.txt".into()), &[]);
    assert_eq!(result, "File: $1, Backup: backup.txt");
}

#[test]
fn chinese_text_after_named_placeholder_still_substitutes() {
    let prompt = "请处理 $target并输出结果";
    let result = substitute_arguments(prompt, &Some("src/main.rs".into()), &["target".into()]);
    assert_eq!(result, "请处理 src/main.rs并输出结果");
}

#[test]
fn chinese_text_around_full_arguments_still_substitutes() {
    let unbraced = substitute_arguments("参数：$ARGUMENTS结束", &Some("a b".into()), &[]);
    assert_eq!(unbraced, "参数：a b结束");

    let braced = substitute_arguments("参数：${ARGUMENTS}结束", &Some("a b".into()), &[]);
    assert_eq!(braced, "参数：a b结束");
}

#[test]
fn multibyte_utf8_template_keeps_char_boundaries() {
    let prompt = "🎉开始 $arg，$0 与 ${ARGUMENTS} 结束🚀 中文$arg中$ARGUMENTS尾";
    let result = substitute_arguments(prompt, &Some("甲 乙".into()), &["arg".into()]);
    assert_eq!(result, "🎉开始 甲，甲 与 甲 乙 结束🚀 中文甲中甲 乙尾");
}

#[test]
fn ascii_digits_and_underscore_still_block_named_placeholder() {
    let prompt = "$target1 $target_ok $target";
    let result = substitute_arguments(prompt, &Some("value".into()), &["target".into()]);
    assert_eq!(result, "$target1 $target_ok value");
}
