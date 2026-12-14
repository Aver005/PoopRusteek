//! Заголовок markdown-файла между `---`: навыки, свои команды и агенты.
//! Не YAML: строки `ключ: значение` и списки `- пункт` под пустым ключом.

pub struct Frontmatter<'a> {
    fields: Vec<(String, String)>,
    pub body: &'a str,
}

impl Frontmatter<'_> {
    /// Значение ключа без кавычек; ключи сравниваются без учёта регистра.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.fields
            .iter()
            .rev()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
            .filter(|v| !v.is_empty())
    }

    /// Список: `a, b`, `[a, b]` или пункты `- a` под ключом.
    pub fn list(&self, key: &str) -> Vec<String> {
        let Some(value) = self.get(key) else {
            return Vec::new();
        };
        value
            .trim_start_matches('[')
            .trim_end_matches(']')
            .split(',')
            .map(|item| unquote(item.trim()).to_string())
            .filter(|item| !item.is_empty())
            .collect()
    }
}

pub fn split(content: &str) -> Frontmatter<'_> {
    let trimmed = content.trim_start_matches('\u{feff}').trim_start();
    let Some(after_open) = trimmed
        .strip_prefix("---")
        .filter(|rest| rest.starts_with(['\n', '\r']))
    else {
        return Frontmatter {
            fields: Vec::new(),
            body: content,
        };
    };
    let Some(end) = find_closing(after_open) else {
        return Frontmatter {
            fields: Vec::new(),
            body: content,
        };
    };
    let head = &after_open[..end];
    let body = after_open[end..]
        .trim_start_matches('-')
        .trim_start_matches(['\r', '\n']);

    let mut fields: Vec<(String, String)> = Vec::new();
    // Значение `>` или `|`: следующие строки с отступом — один текст.
    let mut block = false;
    for line in head.lines() {
        let indented = line.starts_with([' ', '\t']);
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if indented && block {
            push_text(&mut fields, line);
            continue;
        }
        if let Some(item) = line.strip_prefix("- ").filter(|_| !fields.is_empty()) {
            push_item(&mut fields, item);
            continue;
        }
        if indented && !fields.is_empty() {
            push_item(&mut fields, line);
            continue;
        }
        if let Some((key, value)) = line.split_once(':') {
            let value = value.trim();
            block = matches!(value, ">" | "|" | ">-" | "|-" | ">+" | "|+");
            let value = if block { "" } else { unquote(value) };
            fields.push((key.trim().to_lowercase(), value.to_string()));
        }
    }
    Frontmatter { fields, body }
}

/// Закрывающая черта — строка из одних `---`, а не любое вхождение в тексте.
fn find_closing(after_open: &str) -> Option<usize> {
    let mut offset = 0;
    for line in after_open.split_inclusive('\n') {
        if offset > 0 && line.trim_end() == "---" {
            return Some(offset);
        }
        offset += line.len();
    }
    None
}

fn push_item(fields: &mut [(String, String)], item: &str) {
    if let Some((_, value)) = fields.last_mut() {
        if !value.is_empty() {
            value.push_str(", ");
        }
        value.push_str(unquote(item.trim()));
    }
}

fn push_text(fields: &mut [(String, String)], line: &str) {
    if let Some((_, value)) = fields.last_mut() {
        if !value.is_empty() {
            value.push(' ');
        }
        value.push_str(line);
    }
}

fn unquote(value: &str) -> &str {
    value.trim_matches('"').trim_matches('\'')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_values_and_body_are_split() {
        let fm = split("---\nname: Review\ndescription: \"Check it\"\n---\nBody text\n");
        assert_eq!(fm.get("name"), Some("Review"));
        assert_eq!(fm.get("DESCRIPTION"), Some("Check it"));
        assert_eq!(fm.body, "Body text\n");
    }

    #[test]
    fn a_file_without_a_header_is_all_body() {
        let fm = split("just text\n---\nmore");
        assert_eq!(fm.get("name"), None);
        assert_eq!(fm.body, "just text\n---\nmore");
    }

    #[test]
    fn lists_come_in_three_shapes() {
        let inline = split("---\ntools: Read, Grep\n---\n");
        let bracketed = split("---\ntools: [\"Read\", 'Grep']\n---\n");
        let block = split("---\ntools:\n  - Read\n  - Grep\nname: x\n---\n");
        for fm in [inline, bracketed, block] {
            assert_eq!(fm.list("tools"), ["Read", "Grep"]);
        }
    }

    #[test]
    fn a_dash_line_inside_a_value_does_not_close_the_header() {
        let fm = split("---\ndescription: a --- b\n---\nbody");
        assert_eq!(fm.get("description"), Some("a --- b"));
        assert_eq!(fm.body, "body");
    }

    #[test]
    fn a_folded_value_is_one_line_of_text() {
        let fm = split("---\ndescription: >\n  First part,\n  second part.\nname: x\n---\n");
        assert_eq!(fm.get("description"), Some("First part, second part."));
        assert_eq!(fm.get("name"), Some("x"));
    }

    #[test]
    fn crlf_files_parse_the_same() {
        let fm = split("---\r\nname: x\r\n---\r\nbody\r\n");
        assert_eq!(fm.get("name"), Some("x"));
        assert_eq!(fm.body, "body\r\n");
    }
}
