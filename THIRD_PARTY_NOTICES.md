# Third-Party Notices

Dingo's own Rust crates (`crates/dingo-core`, `crates/dingo-cli`) and desktop shell (`desktop/src`) are licensed under **MIT OR Apache-2.0**.

## `dictation-tinyasr` (`desktop/tinyasr-helper/`)

- **License:** **GPL-3.0-or-later** (see `desktop/tinyasr-helper/LICENSE`)
- **Upstream library:** [dkaraush/tinyasr](https://github.com/dkaraush/tinyasr) (pinned commit `27a9038d667b49350b529dfcadb45c210f98be75`, source vendored under `desktop/tinyasr-helper/vendor/tinyasr/` without model binaries)
- **Changes by Dingo (December 2026):** `src/session.rs` limits how much sound one open sentence keeps, so that music, several speakers at once and long silence do not fill the memory.
- **Models:** [TelegramMessenger/TinyASR](https://huggingface.co/TelegramMessenger/TinyASR) (`tr-az.tzf`, `en-es-it-pt.tzf`, `silero_vad.onnx`, `tinylid.bin`) — downloaded separately to the user's local application data directory (`~/Library/Application Support/Dingo/Models/tinyasr/` on macOS, `~/.local/share/dingo/models/tinyasr/` on Windows and Linux).
- **Isolation:** `dictation-tinyasr` is built as a standalone executable outside the root Cargo workspace and invoked solely via stdin/stdout IPC. Dingo core crates do not link against `tinyasr`.
- **Source availability:** If you distribute binaries that include `dictation-tinyasr`, you must comply with GPL-3.0-or-later for that helper binary (include its license text and corresponding source offer/access). The desktop packages carry the license as `licenses/dictation-tinyasr-GPL-3.0.txt`; the source is in this repository.

## Optional Local Speaker Identification (`speaker-id`)

- **Model license:** **Apache-2.0** — WeSpeaker ResNet-34 LM (`wespeaker_en_voxceleb_resnet34_LM.onnx`, published via [k2-fsa/sherpa-onnx](https://github.com/k2-fsa/sherpa-onnx/releases/tag/speaker-recongition-models), verified by SHA-256 and downloaded on demand to `~/Library/Application Support/Dingo/Models/speaker/`).
- **Inference engine:** [sonos/tract](https://github.com/sonos/tract) (`tract-onnx`, Apache-2.0 / MIT), compiled only inside the isolated `dictation-tinyasr` sidecar.

## Supertonic 3 (optional local Read Aloud TTS)

- **Code license:** MIT ([supertone-oss-archive/supertonic](https://github.com/supertone-oss-archive/supertonic))
- **Model weights license:** OpenRAIL-M (cached separately under `~/.cache/supertonic3/`, not committed to this repository)
- **Integration:** Invoked on demand via an isolated local Python venv (`~/Library/Application Support/Dingo/tts-venv` or `DINGO_TTS_PYTHON`) over stdin/stdout without writing audio to disk.
- **Python setup:** uses `uv` from the computer, or downloads [astral-sh/uv](https://github.com/astral-sh/uv) (Apache-2.0 / MIT, pinned version, verified by SHA-256) into Dingo's data folder.

## agent-browser (optional browser testing)

- **License:** Apache-2.0 ([vercel-labs/agent-browser](https://github.com/vercel-labs/agent-browser))
- **Integration:** Not part of Dingo's download. When the user turns on browser testing, Dingo downloads the release binary (pinned version, verified by SHA-256) into its data folder and runs it as a separate program. The file preview runs HTML files in it too.

## File preview (`dingo preview-helper`)

Linked into the `dingo` binary and run in a process of its own. They read local files and make no network requests.

- [calamine](https://github.com/tafia/calamine) (MIT): Excel and OpenDocument sheets
- [office_oxide](https://github.com/yfedoseev/office_oxide) (MIT OR Apache-2.0): Word and PowerPoint
- [hayro](https://github.com/LaurenzV/hayro) (Apache-2.0 OR MIT): PDF pages
- [mermaid-rs-renderer](https://github.com/1jehuang/mermaid-rs-renderer) (MIT): Mermaid diagrams

## Turkish word list (`dingo-mask`)

- **License:** Apache-2.0, Copyright 2018 Ahmet A. Akın, Mehmet D. Akın ([ahmetaa/zemberek-nlp](https://github.com/ahmetaa/zemberek-nlp), commit `62ed4bdf4484`). The text of the license is in `LICENSE-APACHE`.
- **What is used:** `crates/dingo-mask/src/suspects/turkish.txt` is made from the lexicon files `master-dictionary.dict` and `non-tdk.dict` of the `morphology` module and is compiled into the program.
- **Changes by Dingo (December 2026):** another format, without proper names, abbreviations and pronunciations. `make_list.py` beside it makes it again.
- **Names:** `names.txt` beside it has the first names and family names that at least four citizens of Turkey have in [Wikidata](https://www.wikidata.org) (CC0 1.0), without the people themselves. `make_names.py` makes it again.

## Colors and computer load

- Palettes based on [Catppuccin](https://github.com/catppuccin/catppuccin), [Ayu](https://github.com/ayu-theme/ayu-colors), [Tokyo Night](https://github.com/enkia/tokyo-night-vscode-theme), [Gruvbox](https://github.com/morhetz/gruvbox) and [Rosé Pine](https://github.com/rose-pine/rose-pine-theme) (all MIT). Dingo changes a color that would be hard to read.
- [sysinfo](https://github.com/GuillaumeGomez/sysinfo) (MIT): processor and memory use

## Web UI bundle (`crates/dingo-cli/src/web/ui.js`)

Built from `crates/dingo-cli/ui/` and committed so Cargo builds do not need Node.

- [svelte](https://github.com/sveltejs/svelte) `5.64.0` (MIT, Copyright (c) 2016-2026 Svelte Contributors): the compiled reactive runtime bundled into `ui.js`. Its licence text stands at the top of that file and so travels with every package.
