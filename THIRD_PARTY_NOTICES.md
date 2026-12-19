# Third-Party Notices

Adapted code in this repository comes from rust-anything only (listed below). Rattle is referenced as an external build-time tool: no Rattle code is included or adapted.

## rust-anything

License: MIT

### Adapted files

| File in this repository | Upstream source |
| --- | --- |
| `src/model.rs` | rust-anything `src/cases.rs` |
| `src/literals.rs` | rust-anything `src/gate.rs` |

### License text

```text
MIT License

Copyright (c) 2026 Erkam Yaman (erkamyaman)

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

## Rattle

Rattle is developed by Anthropic PBC, Copyright 2026 Anthropic PBC, licensed under Apache-2.0 (see [LICENSES/Apache-2.0.txt](LICENSES/Apache-2.0.txt)). rattle-anything invokes Rattle as an external tool at build time on a worker.

No Rattle file is copied into this repository — templates are written against Rattle's public build rules and the project links to Rattle's skills instead of vendoring them.

The generated workspace must build AnTT with the same Rust compiler and options as Rattle's own build, so `templates/MODULE.bazel.tmpl` and `templates/bazelrc.tmpl` repeat the toolchain pin (versions, download URL pattern and checksums) of Rattle's `rattle/MODULE.bazel` and four option lines of its `rattle/.bazelrc`, as of Rattle commit `3237c1496bb7566637d2bacf51c67d8c984d4e56`. These are interoperability values, not adapted code.

## Trademarks

Rattle is a project of Anthropic; rattle-anything is unofficial and not affiliated with or endorsed by Anthropic.
