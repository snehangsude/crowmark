# Third-party notices

Crowmark's web UI bundles these files. Each keeps its own licence.

| Files | Project | Licence | Copyright |
|---|---|---|---|
| `web/marked.min.js` | [marked](https://github.com/markedjs/marked) 12.0.2 | MIT | (c) 2011-2024 Christopher Jeffrey |
| `web/purify.min.js` | [DOMPurify](https://github.com/cure53/DOMPurify) 3.4.8 | Apache-2.0 or MPL-2.0 (used here under Apache-2.0) | (c) Cure53 and other contributors |
| `web/fonts/iAWriter*.woff2` | [iA Writer fonts](https://github.com/iaolo/iA-Fonts) (Mono S, Quattro S) | SIL Open Font License 1.1 | (c) Information Architects Inc., based on IBM Plex (c) IBM Corp. |

Full licence texts:
- MIT: https://opensource.org/license/mit
- Apache-2.0: https://www.apache.org/licenses/LICENSE-2.0
- SIL Open Font License 1.1: https://openfontlicense.org/open-font-license-official-text/

Rust crates compiled into the binary are listed in `Cargo.lock`; their licences
can be printed with `cargo install cargo-license && cargo license`.
