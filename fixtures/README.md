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
