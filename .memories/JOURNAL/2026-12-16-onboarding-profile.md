# 2026-12-16 — вход через браузер, профиль, `apply_profile`, права из профиля

Пункты 1–4 разбора RFC `.docs/onboarding-profile.md`. Живых прогонов не было.

## 1. Вход в DeepSeek без F12

Enter на пустом поле экрана токена (`View::Onboarding`) открывает chat.deepseek.com
в установленном Chrome/Edge (`provider::deepseek::login_in_browser`, профиль
`<data_dir>/deepseek-browser`, общий с проверкой WAF). По DevTools вкладка
читается раз в секунду (`Target.attachToTarget` + `Runtime.evaluate`):
`userToken.value`, `deepseek-device-id:chat`, путь страницы. Токен берётся, когда
страница ушла с `/sign_in` и показала одно и то же значение дважды подряд: сайт
держит старый токен и на странице входа (видно 2026-12-16 в профиле владельца).
Ждём до 10 минут; итог — `AppEvent::BrowserLoginDone`, конец общий со вставкой
токена (`finish_onboarding`): токен и `device_id` в конфиг, провайдер, чат.
`BrowserLogin` печатает в `Debug` только длину токена.

## 2. Профиль (`src/profile/`)

- Глобальный: `<data_dir>/profile/profile.toml` + `profile.md`. Проектный:
  `.pooprusteek/profile.toml` + `profile.md` рабочей папки.
- Схема: `version`, `draft`, `language` (код), `role`, `domain`, `tone`,
  `verbosity`, `permissions { shell, confirm_writes }`; проект — `task`,
  `template`, `deadline`. `deny_unknown_fields`, поля — одна строка до 200
  символов, заметки до 4000 байт. Ошибка TOML — сообщение и байт, без строки.
- Доверие проектному слою — свой файл `<data_dir>/profile/trusted-projects.json`
  (ключ `config::project_key`, хэш toml+md). Запись через `apply_profile` доверяет
  сама; изменённый вне приложения слой не применяется, `/profile trust` принимает.
  С `pooprusteek trust` не связано: там гейтятся цели запросов, не текст промпта.
- Запись — `util::atomic_write`, не `safe_write`: тот закрывает `.pooprusteek/` от
  модели, а здесь пишет приложение после подтверждения человека.
- Секция промпта (`Loaded::section`) — после навыков, перед правилами проекта;
  заметки в конверте с одноразовой меткой, как у `AGENTS.md`. Кэш в
  `AppState::profile`/`profile_section`, перечитывается на старте, `/cwd`,
  `/profile`, после успешного `apply_profile` и в `reset_to_onboarding`. Не на
  каждом ходу (инвариант 1); правка файла руками видна после `/profile`.
- Harness профиль не читает: прогон должен повторяться.

## 3. `apply_profile` и `/onboarding`

- Инструмент `tools/profile.rs`: закрытая схема (`deny_unknown_fields`), меняются
  только переданные поля, `""` стирает. Подтверждение всегда, мимо белого списка
  (`ToolGate::always_ask`), в окне — сводка «что понял → что настрою» с пометкой
  `⚠ turns ON` при расширении прав (`tools::profile::preview`).
- `/onboarding` отправляет рамку интервью (`assets/onboarding.prompt.md`: 5–7
  вопросов одним сообщением, до двух уточнений, «не знаю» — норма, секреты не
  спрашивать, в конце один вызов `apply_profile`) плюс текущий профиль. В ленте
  видно только `/onboarding`. Файл вне `assets/prompts/`: там каждый файл —
  встроенная роль (тест `embedded_builtin_prompts_cover_assets_dir`).
- Предложение настройки — строкой статуса на старте и после входа, если профиля
  нет. Автозапуск интервью не сделан: ход модели без просьбы человека.
- Бюджеты подняты осознанно: определения инструментов 12 000 → 12 500 (12 347),
  собранный промпт 21 000 → 22 000 (21 508).

## 4. Права из профиля

`ToolGate::limits` (`no_shell`, `confirm_writes`), переживают `with_only`.
`no_shell` отказывает `bash`, `powershell` и `shell_*` и добавляет пояснение в
промпт; `confirm_writes` — `write`/`edit` всегда с подтверждением. Ставятся на
главном ходу, `/agent` и `/btw` (раньше `/btw` шёл с `ToolGate::default()`);
`task` наследует гейт родителя. Пробником проверено: снятый запрет оболочки и
снятая проверка доверия роняют свои тесты.

## Не сделано (из RFC)

- `workspace_only` — отдельная задача: ограничения по пути в инструментах нет.
- Скрытие вызова `apply_profile` в ленте: видно как обычный инструмент.
- Статическая анкета без модели и `draft = true` из неё; i18n интерфейса;
  `enable_skills`, `set_document_defaults`, `create_workspace_layout`.
- Подсказка «перепрофилироваться» при смене задачи.

## Не проверено

- Вход через браузер с настоящим аккаунтом: тесты — разбор ответов DevTools.
- Интервью с живой моделью: следует ли DeepSeek рамке и схеме `apply_profile`.
- Окно подтверждения со сводкой глазами в TUI.

Тесты: 2322 прошло, 0 упало. clippy `-D warnings` и fmt чистые.
