# 2026-12-17 — правка провайдера, окно подтверждения, `/bypass`, скорость t/s

Отзыв владельца после настройки локального провайдера (llama-swap на `:8095`).
Живьём в терминале не проверено; экраны сняты `tui/capture.rs`.

## 1. Экран провайдеров при выключенном шлюзе

- Добавление было только клавишей `a` в приглушённой строке подсказок. Теперь
  в конце списка строка «+ Add a provider…» (Enter открывает мастер), а в
  подсказках клавиша выделена цветом (`key_hint_line` в `tui/render/accounts.rs`,
  общая для всех фокусов экрана и для формы правки).
- `e` открывает `ProviderForm` (`app/gateway_view/provider_form.rs`): адрес,
  модель (набирается руками — сервер может не отвечать), ключ (скрыт; пусто —
  прежний), протокол, вызовы инструментов, `keep_reasoning`. Имя не меняется:
  на нём держатся `active_provider` и запись ключа `account_secret_id(name)`.
- Сохранение — `App::submit_provider_form` → `spawn_blocking`
  (`store_provider_edit`): сначала ключ в хранилище, потом поля одной записью
  `config::set_provider_fields_at` (`None` убирает поле). Итог —
  `AppEvent::LegacyProviderEdited`; память догоняет файл, активный провайдер
  пересобирается. Ключ в памяти `None` означает «прежний».
- На встроенном DeepSeek `e` отвечает подсказкой про `/models`.
- При включённом шлюзе `e` по-прежнему открывает ограничения; правки адреса
  и модели аккаунта нет — не делалось.

## 2. Окно подтверждения и `/bypass`

- Шире: до 120 колонок (было 100). Аргументы под чертой слева, варианты
  пронумерованы, выбранный — строкой выделения во всю ширину, клавиши значками.
- Новый вариант `Grant::Bypass`: Enter на нём разрешает вызов и включает
  `AppState::bypass_approvals` до перезапуска. Клавиши: `1..N` — вариант по
  номеру, Tab/→/`a` и Shift+Tab/← — по кругу, `b` — сразу bypass (Enter
  подтверждает).
- `App::whitelisted` пропускает всё при bypass, кроме `always_ask` (команды в
  режиме плана, запись файлов по профилю, `apply_profile`). Очередь ждущих
  подтверждений после включения проходит сама (`present_next_interaction`).
- `/bypass [on|off]` (`commands/defs/bypass.rs`), в подвале `bypass` цветом
  ошибки, приоритет 0 — не сокращается. `/wipe` сбрасывает флаг. В файл не
  пишется. Харнесс не затронут: у него своё `ApprovePolicy` (инвариант 11).

## 3. Скорость t/s

Док показывал `last_tokens` **прошлого** хода, делённые на всё время текущего
хода вместе с работой команд: 5 t/s при реальных 80–90. Теперь `stream_step`
меряет поток шага (`SpeedMeter` в `agent/runner.rs`): от первого байта до
последнего, раз в 500 мс шлёт `AgentEvent::Speed`, в конце шага — итог, по
`usage.completion_tokens`, если сервер его прислал. `GenerationState` суммирует
закрытые шаги (`record_speed`, `tokens_per_sec`), меньше секунды потока не
показывает. Ожидание первого токена и инструменты в скорость не входят.
`tui/view_model.rs` удалён: держал только старую формулу.

## 4. Контекстное окно

`LLMProvider::context_window` отдаёт `ContextWindow { tokens, pinned }`.
Порядок: поле `context_window` записи `[[providers]]`/аккаунта (`pinned`,
перекрывает `[context] context_window`) → кэш окна шлюза → опрос сервера.
`ContextBudget::learn_provider_window` пускает поверх окна из конфига только
закреплённое.

Опрос — `provider/window_probe.rs`: каталог (`/models`, у Gemini
`/models/{model}`), затем для OpenAI-протокола llama-swap и корень сервера
(`/props`, `/api/ps`, `/api/v1/models`). Поля: `meta.n_ctx`, `max_model_len`,
`loaded_instances[].config.context_length`, `loaded_context_length`,
`context_length`, `max_input_tokens`, `inputTokenLimit`. Обучаемая длина
(`n_ctx_train`, `max_context_length`) не берётся: сервер может держать меньше.
Промах помнится 5 минут; `App::repoll_unknown_window` спрашивает снова после
хода, когда модель уже поднята.

llama-swap владельца (`/v1/models` с `owned_by: "llama-swap"`): без ключа 401.
Любой запрос к `/upstream/<model>/…` **загружает модель**, поэтому проба идёт
туда только если `/running` показывает её в `ready`. Окно запущенной модели —
524288 (`/upstream/<model>/props`). Живая проба новым кодом 2026-12-17: обе
модели спали, ответ `None` за 0.2–0.3 с, ничего не загружено.

В форме правки записи — поле «Context window» (пусто — спросить сервер).
`Account.validate` отвергает окно меньше `MIN_CONTEXT_WINDOW` (512). У
`Account` `deny_unknown_fields`: старая сборка не прочтёт конфиг с этим полем
в `[[accounts]]`.

## Проверки

2338 тестов (из них 5 на заглушке сервера: llama-swap спит/работает, llama.cpp,
пустой ответ, закреплённое окно), clippy `-D warnings` чистый, `cargo fmt`.
`clippy --all-targets` ругается на старые тесты, не на эту работу. Сцены `approval`,
`accounts-off`, `accounts-off-edit` (новая) в `.dev/research/ui/after-providers`.
Сборка на машине владельца падала с os error 1455 (файл подкачки) — повтор
с `-j 1` проходит.
