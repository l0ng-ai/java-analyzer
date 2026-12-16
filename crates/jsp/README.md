# jsp

English | [简体中文](README.zh-CN.md)

JSP template scanning for java-analyzer: the structure of a page, the paths it
contains, and nothing else. No Java analysis, no LSP types — just the text rules
the server needs to answer "where does this path point?".

## What it gives you

- `scan(text)` → every region of the page in order: scriptlet, declaration,
  expression, directive, EL, comment. Tolerant by construction: an unterminated
  `<%` runs to the end of the file, an unbalanced quote inside a scriptlet does
  not swallow the rest of the page, and no input panics.
- `include_targets` / `include_target_at` / `static_includes` → the value and
  byte range of `<%@ include file="...">` and `<jsp:include page="...">`, in
  template text only (a `<jsp:include>` inside a Java string literal is not one).
- `url_literals` / `url_literal_at` → quoted URLs in template text (`src`,
  `href`, `action`, JS string arguments).
- `resolve_include(page, path)` → the file behind a path: leading `/` is
  relative to the webapp root (the directory holding `WEB-INF`), anything else
  is relative to the page. `..` is folded textually, so `WEB-INF/jsp/../x`
  resolves even though the intermediate directory cannot be listed.
- `webapp_root(page)` → the webapp a page belongs to.

## Rules that the real world forced

- **EL is template text.** `${ctx}/js/a.js` is one attribute value. Treating
  `${...}` as a region of its own leaves the quote scan without a closing quote,
  and then nothing is found at all. EL only splits a URL into literal segments,
  and the first segment starting with `/` is the project path.
- **A quote only opens a value after `=`, `(`, `,`, `+`, `:` or `[`.** Prose
  apostrophes (`don't`) otherwise shift the pairing and produce junk paths such
  as `/>` or `/x.html">` — and hide the real URLs after them.
- **A path ends at the first character that cannot be in one.** URLs nested in
  a JS call (`onclick="… Show('${ctx}/a.png')"`) would otherwise carry the
  trailing `')` into the path.
- **`%>` inside a Java region** follows Jasper's `skipUntil`: not an end inside
  a string literal or a block comment, an end inside a line comment.

## Encoding

`pageEncoding="…"` and `contentType="…; charset=…"` are honoured through
`encoding_rs` — the crate `vfs` already depends on — because a GBK page read as
UTF-8 turns every non-ASCII byte into a replacement character, and then both the
paths and the offsets are wrong. Without a declaration the bytes are read as
UTF-8 with replacement.

## Fuzz

`fuzz/fuzz_targets/jsp.rs` slices and resolves arbitrary input and asserts the
invariants: regions ordered and non-overlapping, every range on a character
boundary and inside the text, URL paths starting with `/`, and the decode being
deterministic. `cargo +nightly fuzz run jsp`. The same invariants run as a unit
test (`scan_invariants_hold_for_awkward_inputs`) so they fail on a normal
`cargo test` too.

## Known limits

- EL and tag libraries are not analyzed (no type inference, no TLD completion).
- A `<%@ include %>` is textual concatenation, but imports and declarations of
  the included page are not merged — that belongs to scriptlet analysis, which
  this crate deliberately does not do.
- The paths of `<jsp:include page="<%= … %>">` are dynamic and cannot resolve.

## Probe

`jsp-probe` runs the rules over real pages and is the regression gate:

```sh
cargo run -p jsp --bin jsp-probe -- path/to/page.jsp       # one page
cargo run -p jsp --bin jsp-probe -- --dir src/main/webapp  # all pages, fails on an unresolvable include
cargo run -p jsp --bin jsp-probe -- --urls --misses src/main/webapp
```

On a 207-page webapp: 744 URL literals, 613 resolve to files; of the 131 misses
126 are backend endpoints (`*.html`, `/api/...`, REST paths) and 4 are genuinely
broken static references.
