# fixtures

Seed files shared by parser/layout smoke tests and the fuzz stubs.

| File | Purpose |
| --- | --- |
| `index.html` | Small valid HTML5 document: doctype, `<title>`, a stylesheet link to `style.css`, one inline `<style>` rule, header/nav/main/article structure, headings, a paragraph with inline elements, a list, a placeholder `<img>`, and an empty src-free `<script>`. Parser smoke seed for `browser-dom`. |
| `style.css` | Valid stylesheet exercising the frozen `browser-css` enums: `display: flex`, `position`, `flex-direction`, `justify-content`, `align-items`, `box-sizing`, `text-align`, px and percentage `width`/`height`, `margin`/`padding`, numeric and `bold` `font-weight`, colours, `opacity`, and one `@media (min-width: ...)` block. Also carries a single nested rule as a nesting-depth test (cap 64). Parser/resolver smoke seed for `browser-css` and layout seed for `browser-layout`. |

## Notes

- Phase 0 status (updated in Fase 2: the HTML/CSS parsers and the app integration test now consume these files). They are committed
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

Note: `basic.html` and `styles.html` are well-formed seeds, while `malformed_nesting.html` and `unclosed_tags.html` are intentionally broken error-recovery seeds and must not be "fixed" to valid HTML. All four are parser smoke seeds (consumed by Fase 2 parser tests) and potential fuzz corpus seeds for the `fuzz/` html/css stubs.

## Fase 2 additions

- `flexbox_card.html`: Well-formed HTML5 card-deck page for a future flex layout test. Loads `media_query.css` then `cascade_override.css` (cascade order matters), has `main.card-deck` with three `article.card` children (each `header.card-header` with `span.card-title` + `span.card-badge`, `div.card-media` placeholder text with no external image, `div.card-body` with `h2` + `p`, `footer.card-actions` with `button.card-button.primary` and `button.card-button`), styling by class only except one deliberate inline `style="color: #ff0000"` on the middle card badge. A Fase 3 layout test should assert the cards sit side by side in a row on a wide viewport and stack in a column under the max-width media query; a Fase 2 resolver test should assert the middle badge inline style is present for the cascade test in `cascade_override.css`.
- `media_query.css`: Responsive rules paired with `flexbox_card.html` using only engine-contract properties (`display`, `flex-direction`, `justify-content`, `align-items`, `width`, `margin`, `padding`, `box-sizing`, `color`, `background-color`; no `flex-wrap`). Base `.card-deck` is a flex row with card separation via `.card` margin and `width: 320px` / `padding: 16px` / `box-sizing: border-box`; `@media (max-width: 700px)` switches to column with `width: 100%` cards; `@media (min-width: 701px) and (max-width: 1200px)` sets `width: 300px`; `prefers-color-scheme: dark` and `light` blocks set body/card colors (with `#rgb` shorthand). A Fase 2 resolver test should assert which declarations win at widths 700/701/1200/1201 and under each color scheme; a Fase 3 layout test should assert the resulting row vs column card geometry.
- `cascade_override.css`: Specificity/order/`!important` teaching file paired with the `flexbox_card.html` classes, demonstrating in order: `.card{color:#111}`, a later same-specificity `.card{color:#222}` (source order wins), `main .card{color:#333}` (descendant beats plain `.card`), `.card .card-badge{color:#555}`, `.card-badge{color:#00f !important}` (author `!important` beats both that rule and the middle badge's normal inline `color:#ff0000`), and `*{box-sizing:border-box}` last (specificity 0 loses even when later). A Fase 2 resolver test should assert the winning color for `.card` is `#333`, for every `.card-badge` (including the middle inline-styled one) is `#00f`, and that `box-sizing` resolves without overriding those color winners.
- `malformed_css.css`: Intentionally broken CSS for parser recovery tests; must not be "fixed" to valid CSS. Contains a `.recovery` rule with invalid declarations (missing colon, empty `opacity:` value, unknown `widtth` property, invalid `color: notacolor` value) around valid `margin: 4px` / `padding: 2px`, a stray `}` between rules, a `.survivor{display:block; font-weight:bold}` rule after it, a truncated unclosed `.tail` rule at EOF, and an unterminated comment as the final bytes. A Fase 2 parser test should assert parsing never panics: either a typed `CssError`, or a tolerant Ok in which `.recovery` margin/padding survive and `.survivor` is present.
