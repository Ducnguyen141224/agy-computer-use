# Third-Party Open Source Notices

AGY Computer Use is licensed under the [MIT License](LICENSE). Binary distributions (`agy-computer-use.exe`, `agy_desktop.dll`, and `AGY-Computer-Use-Setup-x64.exe`) incorporate the following open-source components:

---

## 1. QuickJS / QuickJS-NG JavaScript Engine (`crates/agy-quickjs/csrc/quickjs`)

- **License**: MIT License ([crates/agy-quickjs/csrc/quickjs/LICENSE](crates/agy-quickjs/csrc/quickjs/LICENSE))
- **Copyright**:
  - Copyright (c) 2017-2026 Fabrice Bellard
  - Copyright (c) 2017-2024 Charlie Gordon
  - Copyright (c) 2023-2026 Ben Noordhuis
  - Copyright (c) 2023-2026 Saúl Ibarra Corretgé

```text
Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in
all copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL
THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN
THE SOFTWARE.
```

---

## 2. Rust Crate Ecosystem Dependencies

All Rust crate dependencies declared in [Cargo.toml](Cargo.toml) (`windows`, `windows-core`, `tokio`, `tokio-tungstenite`, `serde`, `serde_json`, `regex`, `flate2`, `png`, `url`, `uuid`, `base64`, `rand`, `unicode-normalization`, `futures-util`) are permissively licensed under `MIT` or `MIT OR Apache-2.0`.
