/// Substitute argument placeholders in a skill prompt.
///
/// Supports:
/// - `$arg_name` — named argument from `arg_names`
/// - `$0`, `$1`, ... — positional arguments
/// - `$ARGUMENTS` or `${ARGUMENTS}` — full raw argument string
///
/// If no placeholders are found and args are provided,
/// appends `\n\nARGUMENTS: {args}` to the prompt.
pub fn substitute_arguments(
    prompt: &str,
    args_raw: &Option<String>,
    arg_names: &[String],
) -> String {
    let args_str = match args_raw {
        Some(s) if !s.is_empty() => s.as_str(),
        _ => return prompt.to_string(),
    };

    let positional: Vec<&str> = split_args(args_str);
    // Match longer names first so `$arg` is preferred over `$a`. Replacement
    // is a single pass over the template: values are copied verbatim and must
    // never be rescanned as placeholders.
    let mut named: Vec<(usize, &str, &str)> = arg_names
        .iter()
        .enumerate()
        .filter(|(_, name)| !name.is_empty())
        .map(|(index, name)| {
            (
                index,
                name.as_str(),
                positional.get(index).copied().unwrap_or(""),
            )
        })
        .collect();
    named.sort_by(|left, right| right.1.len().cmp(&left.1.len()));

    let mut result = String::with_capacity(prompt.len());
    let mut any_replaced = false;
    let mut index = 0;
    while index < prompt.len() {
        if !prompt[index..].starts_with('$') {
            let ch = prompt[index..]
                .chars()
                .next()
                .expect("index is on a char boundary");
            result.push(ch);
            index += ch.len_utf8();
            continue;
        }

        let after = &prompt[index + 1..];
        let matched = named.iter().find_map(|&(_, name, value)| {
            (after.starts_with(name) && has_placeholder_boundary(after, name.len()))
                .then_some((name, value))
        });
        if let Some((name, value)) = matched {
            result.push_str(value);
            any_replaced = true;
            index += 1 + name.len();
            continue;
        }

        let digit_len = after
            .bytes()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        if digit_len > 0 {
            if let Some(value) = after[..digit_len]
                .parse::<usize>()
                .ok()
                .and_then(|position| positional.get(position))
            {
                result.push_str(value);
                any_replaced = true;
                index += 1 + digit_len;
                continue;
            }
            result.push('$');
            index += 1;
            continue;
        }

        if after.starts_with("{ARGUMENTS}") {
            result.push_str(args_str);
            any_replaced = true;
            index += 1 + "{ARGUMENTS}".len();
            continue;
        }
        if after.starts_with("ARGUMENTS") && has_placeholder_boundary(after, "ARGUMENTS".len()) {
            result.push_str(args_str);
            any_replaced = true;
            index += 1 + "ARGUMENTS".len();
            continue;
        }

        result.push('$');
        index += 1;
    }

    // Fallback: append if no placeholders were found
    if !any_replaced {
        result.push_str("\n\nARGUMENTS: ");
        result.push_str(args_str);
    }

    result
}

fn has_placeholder_boundary(after_dollar: &str, name_len: usize) -> bool {
    after_dollar[name_len..]
        .chars()
        .next()
        .is_none_or(|ch| !(ch.is_ascii_alphanumeric() || ch == '_'))
}

/// Simple argument splitting: respects double-quoted strings.
fn split_args(s: &str) -> Vec<&str> {
    let mut result = Vec::new();
    let mut chars = s.char_indices().peekable();
    let mut start = None;
    let mut in_quote = false;

    while let Some(&(i, c)) = chars.peek() {
        chars.next();
        match c {
            '"' => {
                if in_quote {
                    in_quote = false;
                } else {
                    in_quote = true;
                    if start.is_none() {
                        start = Some(i + 1);
                    }
                }
            }
            ' ' | '\t' if !in_quote => {
                if let Some(s_idx) = start.take() {
                    let end = if s.as_bytes().get(i.wrapping_sub(1)) == Some(&b'"') {
                        i - 1
                    } else {
                        i
                    };
                    result.push(&s[s_idx..end]);
                }
            }
            _ => {
                if start.is_none() {
                    start = Some(i);
                }
            }
        }
    }

    if let Some(s_idx) = start {
        // Strip a matched closing quote at the very end so it is not part of
        // the value. This must only happen when the quotes are balanced
        // (`in_quote == false`): an unmatched opening quote at the end leaves
        // `s_idx` at `s.len()`, so no stripping happens and the guard below
        // prevents the `start > end` slice panic.
        let mut end = s.len();
        if !in_quote && s.ends_with('"') && s_idx < end {
            end -= 1;
        }
        if s_idx < end {
            result.push(&s[s_idx..end]);
        }
    }

    result
}

#[cfg(test)]
#[path = "../../../../../../tests/unit/tool/impl/builtin/skill/substitute_test.rs"]
mod tests;
