# fixtures

Seed files shared by parser/layout smoke tests and the fuzz stubs.

| File | Purpose |
| --- | --- |
| `index.html` | Small valid HTML5 document: doctype, `<title>`, a stylesheet link to `style.css`, one inline `<style>` rule, header/nav/main/article structure, headings, a paragraph with inline elements, a list, a placeholder `<img>`, and an empty src-free `<script>`. Parser smoke seed for `browser-dom`. |
| `style.css` | Valid stylesheet exercising the frozen `browser-css` enums: `display: flex`, `position`, `flex-direction`, `justify-content`, `align-items`, `box-sizing`, `text-align`, px and percentage `width`/`height`, `margin`/`padding`, numeric and `bold` `font-weight`, colours, `opacity`, and one `@media (min-width: ...)` block. Also carries a single nested rule as a nesting-depth test (cap 64). Parser/resolver smoke seed for `browser-css` and layout seed for `browser-layout`. |

## Notes

- Phase 0 status: no parser consumes these files yet. They are committed
  now so later phases have stable seeds from day one.
- Fuzz use: feed them to the stubs in `../fuzz/` (for example
  `cargo run --manifest-path fuzz/Cargo.toml --bin html < fixtures/index.html`
  from the repository root) and, once cargo-fuzz is adopted, use them as
  the initial corpus seeds.
- No external network references: the only references are `style.css`
  (sibling file), self-links, and the `placeholder.png` image path, which
  intentionally does not need to exist.
- Both fixture files are ASCII only.

## Fase 1 additions

- `basic.html`: Minimal well-formed HTML5 document with no external resources (no `<link>`, `<style>`, or `<img>`). Covers doctype, `html`/`head`/`title`/`meta charset`, `h1`/`h2`, paragraphs with nested `<strong>`/`<em>`/`<a href="https://example.com/">`, unordered and ordered lists, a `thead`/`tbody` table with two rows, a form (`label`/`input`/`button`, `action="#"`), and a footer. A Fase 2 parser test should assert a clean parse with that exact element/text structure and no recovery events.
- `styles.html`: Well-formed page exercising styling paths that mirror `browser-css` contracts: `<link rel="stylesheet" href="style.css">` plus one internal `<style>` block (element selector, `.class`, `#id`, descendant selector, and one `@media (min-width: 600px)` block). Markup uses `header.site-header`, `nav#main-nav`, `article.post featured`, `p.intro.lead`, and a `span` with inline `style="font-weight: 700; color: #333"`. A Fase 2 parser test should assert the document parses cleanly, the link and style elements are found in `head`, and each selector target above is present and matchable.
- `malformed_nesting.html`: Intentionally misnested markup inside an otherwise intact `html`/`head`/`body` skeleton, for error-recovery tests. Cases: crossing inline tags (`<b>bold <i>both</b> italic</i>`), a `<div>` closed before its child `<p>`, stray closing tags (`</section>` with no opener, `</span>` in text), and a list closed out of order (`<ul><li>one<li>two</ul></li>`). A Fase 2 parser test should assert recovery per case (implicit closes, dropped stray end tags, no crash) rather than a clean tree. Must not be "fixed" to valid HTML.
- `unclosed_tags.html`: File ends mid-body at EOF with `<div>`, `<p>`, `<b>`, `<span>`, `<ul>`, and `<li>` elements left open and no `</body></html>`. A Fase 2 parser test should assert the parser implicitly closes all open elements at EOF and still yields the content parsed before EOF. Must not be "fixed" to valid HTML.

Note: `basic.html` and `styles.html` are well-formed seeds, while `malformed_nesting.html` and `unclosed_tags.html` are intentionally broken error-recovery seeds and must not be "fixed" to valid HTML. All four are parser smoke seeds (no parser consumes them yet) and potential fuzz corpus seeds for the `fuzz/` html/css stubs.
