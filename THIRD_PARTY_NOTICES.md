# Third-party notices

Crowmark's web UI bundles these files. Each keeps its own licence.

| Files | Project | Licence | Copyright |
|---|---|---|---|
| `web/marked.min.js` | [marked](https://github.com/markedjs/marked) 12.0.2 | MIT | (c) 2011-2024 Christopher Jeffrey |
| `web/purify.min.js` | [DOMPurify](https://github.com/cure53/DOMPurify) 3.4.8 | Apache-2.0 or MPL-2.0 (used here under Apache-2.0) | (c) Cure53 and other contributors |
| `web/xterm.min.js`, `web/xterm.css` | [xterm.js](https://github.com/xtermjs/xterm.js) 6.0.0 (`@xterm/xterm`, `lib/xterm.js` and `css/xterm.css`; source-map comment removed) | MIT | (c) 2017-2019 The xterm.js authors, (c) 2014-2016 SourceLair Private Company, (c) 2012-2013 Christopher Jeffrey |
| `web/xterm-addon-fit.min.js` | [xterm.js fit addon](https://github.com/xtermjs/xterm.js/tree/master/addons/addon-fit) 0.11.0 (`@xterm/addon-fit`, `lib/addon-fit.js`; source-map comment removed) | MIT | (c) 2019 The xterm.js authors |
| `web/xterm-addon-web-links.min.js` | [xterm.js web links addon](https://github.com/xtermjs/xterm.js/tree/master/addons/addon-web-links) 0.12.0 (`@xterm/addon-web-links`, `lib/addon-web-links.js`; source-map comment removed) | MIT | (c) 2017 The xterm.js authors |
| `web/fonts/iAWriter*.woff2` | [iA Writer fonts](https://github.com/iaolo/iA-Fonts) (Mono S, Quattro S) | SIL Open Font License 1.1 | (c) Information Architects Inc., based on IBM Plex (c) IBM Corp. |

Full licence texts:
- MIT: https://opensource.org/license/mit
- Apache-2.0: https://www.apache.org/licenses/LICENSE-2.0
- SIL Open Font License 1.1: https://openfontlicense.org/open-font-license-official-text/

Rust crates compiled into the binary are listed in `Cargo.lock`; their licences
can be printed with `cargo install cargo-license && cargo license`.
