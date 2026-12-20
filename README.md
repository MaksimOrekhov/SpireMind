# SpireMind

SpireMind — локальный советник для одиночных забегов Slay the Spire 2. SM-01 запускает опубликованную модель Instinct на CPU и ранжирует действия Ironclad A10 в симуляторе Spire Mentor для игры `v0.111.0`. SM-02 добавляет подключение к запущенной игре через Advisor Mode. SM-03 добавляет выбор чекпойнта по персонажу для боя, карточной награды и карты.

В [офлайн-прототипе SM-05](docs/research/sm05-turn-planning.md) команда `plan-turn` анализирует снимок боя, а `plan-benchmark` сравнивает пары симуляторных забегов. Основной совет Instinct сохраняется. [Информационный план HUD и отдельный эксперимент на двух ходах](docs/research/sm05-preview-and-scenarios.md) подготовлены для ревью. Флаг `--hud-plan` по умолчанию выключен. Для автономного исследования доступна команда `plan-scenarios`.

В [прототипе SM-06](docs/research/sm06-run-strategy.md) команда `spiremind strategy docs/examples/strategy.json` разбирает две демонстрационные колоды без подключения к игре. В новой паре DLL и CLI клавиша **F5** скрывает раздел стратегии, **F4** переключает весь HUD. До ревью установка этой сборки не предусмотрена.

## Установка и запуск

Нужны Git, Python 3.12 для первоначальной загрузки и `rustup`. На Windows x64 установите Visual Studio 2022 Build Tools с нагрузкой **Desktop development with C++**, MSVC и Windows SDK. На macOS нужны Xcode Command Line Tools (`xcode-select --install`). Rust 1.99.1 задан в `rust-toolchain.toml`. Для сборки зависимости берутся из `Cargo.lock`.

Из корня репозитория выполните:

```text
python scripts/setup.py
cargo build --release --locked
cargo run --release --locked -- recommend combat --seed 160000008
cargo run --release --locked -- recommend card-reward --seed 160000000
cargo run --release --locked -- recommend map --seed 160000000
```

Если на macOS Python доступен под именем `python3`, используйте его для `scripts/setup.py`. Скрипт скачивает закреплённую ревизию исходников и проверяет SHA‑256 обоих официальных чекпойнтов. После установки и сборки CLI работает в офлайне. Для `cargo` можно добавить `--offline`. Инференс использует нативные Rust-библиотеки и не требует Steam, Godot, .NET, PyTorch, GPU или сервер.

Для бенчмарка на Windows используйте собранный CLI. На macOS тот же исполняемый файл доступен как `./target/release/spiremind`.

```powershell
.\target\release\spiremind.exe benchmark --runs 10 --timeout-seconds 120
```

## Что возвращает CLI

- `recommend` воспроизводит забег по `--seed` и останавливается на первом подходящем решении с несколькими классами Instinct. `state.id` содержит симуляторный seed и индекс решения. `provenance` содержит точный commit движка, игру, модель, хеш и профиль входных данных.
- `legal_actions` содержит каждое законное действие с локальным `action_id`. Поле `detail` указывает экземпляр карты в руке, цель, карточку предложения, пропуск или координаты узла, где применимо. Индексы начинаются с нуля и действуют в пределах `state.id`.
- `recommendations` ранжирует классы модели. Один класс может объединять эквивалентные экземпляры карт. Список `action_ids` сохраняет все варианты, `representative_action_id` совпадает с представителем из upstream. Сортировка по логиту убывает, равные логиты сохраняют меньший `class_id` первым. `policy_probability` — softmax по классам доступных действий. Экспортированный чекпойнт содержит policy head, поэтому вероятность победы отсутствует.
- `latency_ms.forward` измеряет только проход модели. `benchmark` возвращает счётчики по итогам забегов, длительность и распределение времени forward pass. При незавершённой панели он выводит частичный отчёт и возвращает код 1. `recommend` сообщает о недоступном состоянии или проблеме с моделью JSON-сообщением в stderr и также возвращает код 1.

Для тестов без весов запустите `python scripts/setup.py --source-only`, затем `cargo test --release --locked`. Реальный smoke запускается отдельно: `cargo test --release --locked model_smoke -- --ignored --nocapture`. См. [фактические результаты и команды](docs/research/poc-results.md).

[Архитектура](docs/architecture.md) · [ADR интеграции](docs/adr/0001-engine-integration.md) · [Исследование upstream](docs/research/upstream.md) · [Дорожная карта](docs/roadmap.md) · [Уведомление MIT](THIRD_PARTY_NOTICES.md)

## SM-02. Советник для запущенной игры

Live-клиент читает `advice_request` мода **Spire Mentor 0.11.10** с закреплённым расширением наблюдателя SpireMind. Допускаются стандартные одиночные забеги A0–A10 в игре `v0.111.0` (`41cef1ea`) или `v0.111.1` (`cc1f9462`). A4–A9 проверены на офлайн-панели. Для A6 и A9 нужен CLI новее `cfc18d9`. [Живая валидация SM-02](docs/research/native-current-live-validation.md) · [Матрица SM-04](docs/research/sm04-expanded-decisions.md) · [Итоги SM-04](docs/research/sm04-final-validation.md)

Встроенный HUD готовится командой `python scripts/prepare_observer.py --hud --output .local/hud-source`. Запустите клиент с `live --native-current --release-info <release_info.json>`. HUD автоматически согласует версию протокола с клиентом и переключается по F4. Его отдельная сборка включает только наблюдение и отображение. Для установки DLL требуется отдельное согласование. [Сборка, протокол, проверка и откат HUD](docs/research/native-current-hud.md)

### Терминальный режим с предыдущим наблюдателем

Сборка наблюдателя `--native-current` включает боевой профиль C и работает с тем же флагом клиента. [Контракт, сборка и сценарий проверки](docs/research/native-current-prototype.md)

1. Установите BaseLib 3.4.7 и сборку Spire Mentor 0.11.10 с [расширением жизненного цикла](docs/research/live-results.md#сборка-расширения-наблюдателя). Запустите игру с модами. В **Mod Configuration → Spire Mentor** выключите **Auto-launch Python advisor** и включите режим **Coach** или **Hints**. Оставьте Auto Play и Auto Battle выключенными.
2. Из корня SpireMind выполните `python scripts/setup.py`, затем `python scripts/setup.py --check-source`. Соберите `cargo build --release --locked` в **x64 Native Tools Command Prompt for VS 2022**. Обновлённый MSVC нужен для транзитивного кода upstream. При запуске уже собранного CLI компилятор и Python не используются.
3. Запустите советник в отдельном терминале. Обязательный `--release-info` указывает на `release_info.json` установленной игры. Клиент проверяет точную пару версии и коммита до подключения.

```powershell
$release = 'D:\SteamLibrary\steamapps\common\Slay the Spire 2\release_info.json'
.\target\release\spiremind.exe live --release-info $release
```

Вручную начните или продолжите стандартный одиночный забег Ironclad. В терминале позиция и индексы относятся к текущему снимку. Ранжирование выражает вероятность выбора класса действия. Статус `forced` означает ровно одно легальное действие без оценки модели. `blocked` сообщает причину отказа. `stale` аннулирует предыдущий совет. Пока мод подтверждает ту же позицию, совет остаётся видимым. Через 1,5 с без позиционного подтверждения клиент очищает совет и переподключается для получения нового снимка. Отдельное окно Spire Mentor `Hints` показывает состояние собственного интерфейса мода. В бою при переподключении клиент использует видимый граф карты из свежего снимка, если подтверждены текущий узел и история посещений.

Для проверки сохраните санитизированные снимки и результаты в игнорируемом каталоге. `--json` выводит события в JSON Lines с явной инвалидацией и подтверждениями `confirmed`. `receive_to_result_ms` отсчитывается от приёма полного кадра до публикации результата после первого подтверждения. Мод не присылает сопоставимую метку времени захвата экрана.

```powershell
New-Item -ItemType Directory -Force .local/live-captures | Out-Null
.\target\release\spiremind.exe live --release-info $release --json --capture-dir .local/live-captures |
  Tee-Object -FilePath .local/live-captures/events.jsonl
$snapshots = @(Get-ChildItem .local/live-captures -Filter 'advisor-*.json' | Select-Object -ExpandProperty FullName)
.\target\release\spiremind.exe replay @snapshots
python scripts/live_metrics.py .local/live-captures/events.jsonl --captures .local/live-captures
```

В профиле по умолчанию live требует `spiremind_power_visibility=1` и булев `observer_visible` для каждого боевого эффекта. `replay` продолжает открывать старые санитизированные снимки и распознаёт версию боевых кадров C.

Для разбора блокировок добавьте к запуску `live` параметр `--blocked-corpus .local/blocked-a0`. Укажите новый каталог. Команда `python scripts/coverage_panel.py blockers .local/blocked-a0` ранжирует санитизированные причины отказов. ID эффекта указан, если игра подтвердила его видимость и он найден в закреплённом реестре. `spiremind compatibility` запускает отдельный офлайн-набор с исходным движком и весами Instinct. [Таблица эффектов и результаты](docs/research/combat-compatibility.md)

`spiremind held-out` проверяет позиции из независимых кампаний, которые проходит Instinct. Для боёв с Glam, Vigorous, Swift, Sown и зельями с выбором противника сборка наблюдателя передаёт дополнительные признаки из игрового интерфейса. [Аудит проектора и методика проверки](docs/research/combat-projection-audit.md)

Для реликвий с состоянием срабатывания обновлённый наблюдатель передаёт видимый статус иконки или подтверждение из журнала текущего боя. Архивная выборка на 2 269 позиций используется для регрессии, новая проверочная выборка задаётся через `held-out --first-seed`. [Аудит реликвий и результаты](docs/research/relic-observation-audit.md)

`spiremind architecture` сравнивает строгий адаптер, нативный Advisor и эксперимент с текущими параметрами боя без фактических будущих исходов. Команда работает на симуляторных панелях. [Сравнение архитектур](docs/research/advisor-architecture-experiment.md)

Остановите CLI через `Ctrl+C`. Чтобы отключить мод, переведите его в режим **Off** или выключите в меню модов. Для отката ручной установки закройте игру и вынесите папку `mods/SpireMentor` из каталога игры. `mods/BaseLib` оставьте, если она нужна другим модам. Для Workshop-установки отпишитесь от Spire Mentor. [ADR live bridge](docs/adr/0002-live-bridge.md)

## SM-03. AllChar

Выберите любого из пяти персонажей при запуске стандартного одиночного забега с `live --native-current`. Клиент выбирает исходный чекпойнт 9.0B для Ironclad и общий `allchar_e2e_d4500_ema0999.e2ew` для Silent, Defect, Regent и Necrobinder. `replay` применяет те же правила, в том числе к файлам разных персонажей за один запуск. Опциональные `--weights` и `--allchar-weights` указывают на локальные копии закреплённых чекпойнтов.

Для новых персонажей соберите наблюдатель из этой ветки. Клиент проверяет `spiremind_allchar=1` в native-current и сообщает о несовместимой сборке мода. Пользовательская проверка четырёх новых персонажей в игре остаётся отдельной от результатов симулятора. [Матрица совместимости и воспроизведение](docs/research/allchar-integration.md)
