//! Ответ, который объявляет работу вместо неё: «Создам три файла.» и конец хода.
//! Ловим только узкую форму — последнюю фразу с действием от первого лица.

use regex::Regex;
use std::sync::LazyLock;

/// Длинный ответ без вызова — это ответ, а не объявление.
const MAX_ANNOUNCEMENT_CHARS: usize = 600;
/// Текст перед блоком кода в форме «Создам файлы:» и сами файлы в чате.
const MAX_LEAD_IN_CHARS: usize = 300;

static RU: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:(?:сейчас|теперь|далее|дальше|затем|итак|хорошо|ок|окей|отлично|сначала)[,\s]+)*(?:я\s+)?(?:(?:сейчас|теперь|сначала|тогда)\s+)?(?:созда[мю]|сделаю|напишу|запущу|запускаю|исправлю|добавлю|проверю|начну|начинаю|займусь|перейду|попробую|обновлю|установлю|перепишу|удалю|приступаю|выполню|реализую|прочитаю|посмотрю|изучу|подготовлю|настрою|соберу|разберусь|прочту|открою|поищу|найду|гляну|продолжу|читаю|смотрю|изучаю|проверяю|открываю|ищу|разбираюсь|правлю|исправляю|добавляю|обновляю|пишу|переписываю|собираю|устанавливаю|удаляю|настраиваю|продолжаю|давайте?\s+(?:я\s+)?\w+)\b",
    )
    .expect("RU announcement pattern")
});

static EN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:(?:now|next|then|ok|okay|alright|great|so|first)[,\s]+)*(?:i(?:'ll| will| am going to|'m going to| shall)|let me|let's|i'm about to|i am about to)\s+(\w+)",
    )
    .expect("EN announcement pattern")
});

/// Глаголы, после которых «I'll …» — вежливое завершение, а не обещание работы.
const EN_CLOSINGS: [&str; 9] = [
    "know", "wait", "leave", "stop", "keep", "be", "await", "stand", "hold",
];

/// Объявляющая фраза или `None`. Ответ, кончающийся вопросом, — законный конец хода.
pub fn announced_work(visible: &str) -> Option<String> {
    let text = visible.trim();
    if text.is_empty() {
        return None;
    }
    if let Some(fence) = text.find("```") {
        let lead = text[..fence].trim_end();
        let lead_in = lead.chars().count() <= MAX_LEAD_IN_CHARS && lead.ends_with(':');
        // Код в чате бывает самим ответом (график, пример); ловим только файлы.
        return last_sentence(lead)
            .filter(|sentence| lead_in && names_files(sentence) && is_announcement(sentence))
            .map(str::to_string);
    }
    if text.chars().count() > MAX_ANNOUNCEMENT_CHARS || text.ends_with('?') {
        return None;
    }
    last_sentence(text)
        .filter(|sentence| is_announcement(sentence) || is_announcement(last_clause(sentence)))
        .map(str::to_string)
}

/// Часть фразы после последнего тире или точки с запятой: «Нашёл два файла — читаю их».
fn last_clause(sentence: &str) -> &str {
    [" — ", " – ", " - ", "; "]
        .iter()
        .filter_map(|mark| sentence.rfind(mark).map(|at| at + mark.len()))
        .max()
        .map_or(sentence, |start| sentence[start..].trim())
}

/// Последняя фраза: после последнего конца предложения или строки.
fn last_sentence(text: &str) -> Option<&str> {
    let body = text.trim_end_matches(['.', '!', ':', '…', ' ', '\n', '\r']);
    let start = body.rfind(['.', '!', '?', '…', '\n']).map_or(0, |at| {
        at + body[at..].chars().next().map_or(1, char::len_utf8)
    });
    let sentence = body[start..]
        .trim()
        .trim_start_matches(['-', '*', '•', ' '])
        .trim();
    (!sentence.is_empty()).then_some(sentence)
}

fn names_files(sentence: &str) -> bool {
    let lower = sentence.to_lowercase();
    lower.contains("файл") || lower.contains("file")
}

fn is_announcement(sentence: &str) -> bool {
    if RU.is_match(sentence) {
        return true;
    }
    EN.captures(sentence)
        .and_then(|caps| caps.get(1))
        .is_some_and(|verb| !EN_CLOSINGS.contains(&verb.as_str().to_lowercase().as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_announcements_seen_in_real_runs_are_caught() {
        for reply in [
            "Директория пуста, только .gitkeep. Создам три файла.",
            "Интерактивный режим не поддерживается. Создам проект вручную.",
            "Теперь исправлю тест.",
            "Хорошо, сейчас напишу скрипт…",
            "The directory is empty. I'll create the three files now.",
            "Let me write the fix.",
            "Next, I will run the tests.",
        ] {
            assert!(announced_work(reply).is_some(), "{reply}");
        }
    }

    #[test]
    fn files_written_into_the_chat_after_a_lead_in_are_caught() {
        let reply = "Создам три файла:\n\n```html\n<!doctype html>\n```\n\n```css\nbody{}\n```";
        assert_eq!(announced_work(reply).as_deref(), Some("Создам три файла"));
    }

    #[test]
    fn real_answers_and_polite_closings_are_left_alone() {
        for reply in [
            "Готово: созданы index.html, style.css и script.js, страница работает.",
            "Создать файл или только показать план?",
            "Let me know if you want the CSS split out.",
            "I'll wait for your decision on the schema.",
            "Тест падает из-за опечатки в имени поля; я исправил её в `src/a.rs`.",
            "",
        ] {
            assert_eq!(announced_work(reply), None, "{reply}");
        }
    }

    /// Ложное срабатывание на корпусе сессий: график в чате и был ответом.
    #[test]
    fn a_deliverable_drawn_in_the_chat_is_not_an_announcement() {
        let reply = "Сделаю аккуратный ASCII-график:\n\n```\n|###|\n```\n\nСгладил столбцы.";
        assert_eq!(announced_work(reply), None);
    }

    #[test]
    fn the_session_corpus_announcements_are_caught() {
        for reply in [
            "Теперь создаю конфигурационные файлы и исходный код проекта.",
            "Проект создан. Установлю зависимости и запущу dev-сервер.",
        ] {
            assert!(announced_work(reply).is_some(), "{reply}");
        }
    }

    /// Живой прогон 2026-12-17 на Qwen: оба ответа закончили ход без вызова.
    #[test]
    fn work_in_the_present_tense_and_after_a_dash_is_caught() {
        for reply in [
            "Есть уже `browser.rs` и `waf.rs` — читаю их и клиент.",
            "Нет. Сделал только карту дерева — нашёл `browser.rs`, но ещё не читал. Читаю сейчас.",
            "Нашёл обработчик; проверяю, где он вызывается.",
        ] {
            assert!(announced_work(reply).is_some(), "{reply}");
        }
    }

    #[test]
    fn a_finished_clause_after_a_dash_is_left_alone() {
        for reply in [
            "Готово — тесты проходят, файл `a.rs` исправлен.",
            "Поле переименовано; сборка чистая.",
            "Причина в кэше — ищут его по старому ключу.",
        ] {
            assert_eq!(announced_work(reply), None, "{reply}");
        }
    }

    #[test]
    fn an_explanation_with_code_is_not_an_announcement() {
        let reply = "Вот как это устроено:\n\n```rust\nfn main() {}\n```\n\nФункция пустая.";
        assert_eq!(announced_work(reply), None);
    }

    #[test]
    fn a_long_answer_ending_with_a_plan_line_is_an_answer() {
        let reply = format!("{}\n\nСоздам файлы позже.", "Подробный разбор. ".repeat(40));
        assert_eq!(announced_work(&reply), None);
    }

    #[test]
    fn the_announcement_must_be_the_last_sentence() {
        assert_eq!(
            announced_work("Создам три файла. Все три созданы и проверены."),
            None
        );
    }
}
