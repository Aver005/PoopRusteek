# 2026-12-16 — профиль Chrome и поведение аккаунта DeepSeek

Повод: исследование «лёгкие замены Chromium для гибрида» (заметки и отчёт лежат
локально в `.dev/research/`, в репозиторий не входят). Вывод исследования: на
пути чата сайту нечего подписывать сверх того, что делает провайдер (PoW своим
WASM, `x-hif-*` GET-запросом). Обёртки DeepSeek в 2026 году теряли аккаунты из-за
поведения и противоречивых заголовков, а не из-за транспорта. Все сведения о
DeepSeek взяты из неофициальных обёрток, официального описания нет.

Живых прогонов не было: на аккаунте владельца их не делать (`STATE.md`, 2026-12-14).

## Что сделано

**Заголовки как у Chrome 159** (`client::insert_browser`). Раньше уходил UA
`Chrome/153` без `sec-ch-ua*`, `sec-fetch-*`, `Origin`, `Referer`,
`Accept-Language`, `Accept-Encoding`, зато с `accept-charset: UTF-8` и ручным
`Host` от клиента Android. Теперь:

- UA и `sec-ch-ua` строятся от одной константы `CHROME_MAJOR`; список брендов
  повторяет алгоритм Chromium (`GetGreasedUserAgentBrandVersion`), тест сверяет
  его со строками настоящего Chrome 120, 123, 124, 131, 138;
- `sec-fetch-site`: `same-origin` для `/api/`, `same-site` для `hif-*.deepseek.com`
  (тот же сайт deepseek.com, другой origin; ds-free-api шлёт `cross-site`, это
  против спецификации);
- GET того же origin уходит без `Origin` (`http::same_origin_get`), как у Chrome;
- запросы `hif` раньше шли вообще без заголовков, теперь с тем же профилем.

`Accept-Encoding: gzip, deflate, br, zstd` задан вручную. Старый комментарий
говорил, что ручной заголовок выключает распаковку; в reqwest 0.13 это не так:
решение принимает `tower_http::decompression` по возможностям клиента и
`Content-Encoding` ответа. Проверено тестом
`a_gzip_reply_is_unpacked_with_a_hand_set_accept_encoding` (локальный сервер).
Возможности `gzip`, `deflate`, `brotli`, `zstd` включены в reqwest для всего
приложения: новые крейты `async-compression`, `brotli`, `zstd-sys` (C).

**Одна генерация на аккаунт** (`http::generation_gate`). Семафор на токен, общий
для всех провайдеров процесса: TUI, `/serve` и шлюз строят их порознь. Место
держится весь `drive_completion` — с повторами и дописыванием. Ожидание идёт под
`OwnWait`, пульс держит сторож простоя (до `PULSE_LIMIT`, 10 мин). В шлюзе
`Account::max_concurrency()` для `deepseek_web` теперь всегда 1, иначе шлюз
считал бы аккаунт свободным, а запросы стояли бы в очереди провайдера.

**Отложенное удаление временных сессий** (`deepseek/deletions.rs`).
`discard_remote_session` больше не удаляет сразу, а сдаёт id в очередь
процесса: пачка уходит через 5 мин после последней сдачи (не позже 15 мин от
первой), по одной с шагом 3 с. На выходе очередь дожимается
`flush_pending_deletions`: TUI (3 с), harness (5 с), `--proxy` (5 с). Убитый
процесс оставит сессии в истории веба, их видно в `/delete` с фильтром Remote.

**Мьют** (`biz_code 5`, «user is muted») — отказ класса `AccountBlocked` с
подсказкой (`stream::completion_refusal`). Шлюз уводит следующие запросы на
другой аккаунт и перепроверяет этот через час.

## Не сделано

- Версия клиента из живого бандла. `2.10.2` снята с `main.js` 2026-12-14,
  переопределяется `[provider] client_version`; разбор бандла без живой проверки
  был бы угадыванием. У обёрток встречается 2.0–2.5 — расхождение не разрешено.

## Снято с живого сайта (Chrome 159, Playwright, бандл `main.6aa7b8201e.js`)

Совпадает с клиентом: весь набор `insert_browser` побайтно, включая `priority:
u=1, i` и `sec-ch-ua` (`"Google Chrome";v="159", "Not/A)Brand";v="8",
"Chromium";v="159"`); `Origin` только на POST и на `hif`; `x-client-version:
2.10.2` (жёстко в бандле); смещение пояса в секундах; локаль по умолчанию
`en_US`. GET сайт шлёт без `content-type`. `hif-dliq` у владельца не
разрешается по DNS — сайт шлёт ответ с одним `x-hif-leim` и получает 200.

Расходится:

- тело `chat/completion` у сайта: `chat_session_id, parent_message_id,
  model_type, prompt, ref_file_ids, thinking_enabled, search_enabled, action:
  null, preempt: false, shumei_device_id`. У нас лишние `model`, `stream`,
  `temperature`, `max_tokens`, нет трёх последних, ключи по алфавиту;
- `shumei_device_id` — отпечаток SDK Shumei (`fp.min.js`, ждёт 1 с); при сбое
  SDK сайт сам шлёт `null`;
- `hif` у сайта несёт `x-client-*` (без `x-device-id` и токена), у нас нет;
- `Referer` внутри чата — `/a/chat/s/<id>`, у нас всегда корень;
- cookie `aws-waf-token` (AWS WAF), `smidV2`, `ds_session_id` — у нас нет.
  Сайт распознаёт `202` + `x-amzn-waf-action: challenge` и `405` + `captcha`;
  наш клиент `202` считает успехом;
- на старте сайт шлёт `POST users/auth_token/check_device`; после ответа
  заранее создаёт пустую сессию для следующего чата.

## Второй заход: правки по снимку

- **Тело ответа** — `stream::CompletionBody`: структура, а не `json!`, потому что
  serde_json без `preserve_order` сортирует ключи `Value`. `send_json_request`
  принимает любое `Serialize`. Тест сверяет тело с эталоном побайтно.
- **`Referer`** страницы чата (`client::insert_session_referer`) — на ответе,
  дописывании и истории. Правка и перегенерация лежат в `dead_code`, не тронуты.
- **`hif`** получает `x-client-*` из заголовков запроса ответа
  (`client::identity_only`).
- **WAF** (`waf.rs`). Распознавание как у сайта, класс отказа `AccountBlocked`.
  `send_with_retry` при проверке открывает браузер один раз и повторяет запрос
  с cookie; второй отказ — `give_up`, перерыв 10 минут. Окна не открываются
  параллельно (`SOLVING`), cookie одна на процесс: WAF смотрит на машину, а не
  на аккаунт. Загрузка файла cookie несёт, но проверку не решает: её раньше
  проходит запрос PoW.
- **Браузер** (`browser.rs`): Chrome, затем Edge, затем Chromium из обычных мест
  и PATH; `--app=chat.deepseek.com`, `--remote-debugging-port=0`, профиль
  `<data_dir>/deepseek-browser`. Порт из `DevToolsActivePort`, cookie — по
  `Storage.getCookies` раз в секунду: вызов 60 с, капча 180 с. Новый крейт
  `tokio-tungstenite` (только `handshake`, без TLS).

## Не проверено

- Работа нашего клиента против настоящего chat.deepseek.com.
- Запасной путь проверен с настоящим Chrome (`#[ignore]`-тест
  `a_real_browser_hands_over_the_waf_cookie`, чистый профиль без входа):
  cookie 418 символов через 3,6 с, срок около 4 суток, процесс Chrome закрылся.
  Edge не проверен: на машине владельца его нет в обычном месте.
  Неизвестно, принимает ли WAF cookie, полученную в Chrome/Edge, от клиента с
  другим TLS-отпечатком; выставляет ли `--remote-debugging-port` признаки
  автоматизации для скрипта проверки.
- Удержание места в `drive_completion` проверено чтением: без сети тестом его
  не достать.
- Порядок заголовков и HTTP/2-отпечаток остались как у reqwest; Playwright
  показывает заголовки отсортированными, порядок на проводе так не снять.
- `model_type` сайта на втором сообщении чата (снято только первое).

Тесты: 2302 прошло, 0 упало. `cargo clippy --bin pooprusteek -- -D warnings` чист.
