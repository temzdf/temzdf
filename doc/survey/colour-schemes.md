# Colour schemes and highlight groups

Question (2026-12-03): before temzdf gets colour schemes, how do other
programs let users, plugins and themes name styles (highlight groups,
faces, scopes, colour ids) and set their colours? Editors (Vim, Neovim,
Emacs, Helix, Kakoune, VS Code, Sublime Text, Zed, JetBrains),
multiplexers and terminals (tmux, zellij, kitty, WezTerm), TUI libraries
(Textual, Ratatui, Lip Gloss) and palette specs (base16).

Status: research only, no decision. **[V]** read in the official
documentation or the source on the date, **[?]** reported by a search or
recalled, not confirmed in what was read. What temzdf has now:
`highlight(name, { fg, bg, bold, ... })` for text panes (colours
`"#rrggbb"`, a palette index or `"default"`; attributes left out show what
is under them), built-in groups (`Selection`, `Search`, `CursorLine`,
`LineNr`, ..., the Markdown viewer's `MarkdownH1` ..., the code groups
`Comment`, `String`, ...), `text.setOptions({ highlights })` as Neovim's
`winhighlight`, and the options `foreground`, `background` and `palette`
for terminal panes and GUI clients (`doc/config.md`). No links, no
plugin defaults, no reading a group back, no colour scheme unit.

## The unit of a named style

| Kind | Where |
|---|---|
| Highlight group | Vim `:hi`, Neovim `nvim_set_hl` [V] |
| Face | Emacs `defface` [V], Kakoune `set-face` [V] |
| Dotted scope name | Helix theme keys [V]; TextMate scopes in VS Code `tokenColors` and Sublime Text `rules` [V]; Neovim's tree-sitter captures `@function.call` [V] |
| Flat colour id | VS Code `colors` (`editor.background`, hundreds of ids) [V]; Zed `style` keys [V] |
| Attribute key | JetBrains `TextAttributesKey` [V] |
| Few semantic tokens | Textual `$primary` and derived shades [V]; zellij components (`base`, `background`, `emphasis_0`..`3`) [V]; base16 slots `base00`..`base0F` [V] |
| Style per option | tmux `status-style`, `pane-border-style`, ... (no names) [V] |

Attributes are much alike: foreground, background, an underline colour
(Vim `guisp`/`ctermul`, Neovim `sp`, Kakoune's third colour, tmux `us=`),
bold, dim, italic, reverse, strikethrough, overline, underline styles
(single, double, curly, dotted, dashed: Vim's `attr-list`, Neovim, Helix,
Kakoune, tmux) [V]. Vim keeps three sets (`term`, `cterm`, `gui`) and
`'termguicolors'` picks the GUI colours in a terminal; Neovim defaults
`cterm` to the GUI attributes; Helix, Kakoune, VS Code and Zed have one
set [V].

## Inheritance and fallback

Four kinds:

- **Whole-group links**: Vim and Neovim `link` [V]. All or nothing; a
  link combined with attributes in `nvim_set_hl` keeps only the link; a
  `:hi` on a linked group in Vim drops the link silently [V].
- **Per attribute**: Emacs `:inherit` (one face or a list, earlier
  winning; unspecified attributes fall to the parents, then `default`)
  [V]; Kakoune `@base` (attributes merge onto the base face, which may be
  the same face of the outer scope; `+F`, `+f`, `+g`, `+a` make parts
  final) [V].
- **By the name's prefix**: Helix (`ui.text.focus`, then `ui.text`, then
  `ui`; syntax takes the longest matching key; the first hit is used
  whole, not merged) [V]; Neovim's tree-sitter groups (`@comment.lua`
  falls back to `@comment`, many link to the classic groups) [V];
  TextMate scope selectors (prefixes, descendants, exclusions,
  specificity) [V].
- **An explicit fallback**: JetBrains keys made with a fallback key
  (`createTextAttributesKey("MY_KW", DefaultLanguageHighlighterColors.KEYWORD)`)
  [V]; VS Code extension colours whose default may name another colour id
  [V].

Whole themes inherit too: Helix `inherits = "other"` (the palettes
merged) [V], JetBrains schemes with a parent scheme [?], VS Code's
`include` in a theme file [?].

## Defaults a plugin gives, which themes and users override

| | How |
|---|---|
| Vim | `hi default ...` and `hi default link ...`: ignored when the group has settings or a link already [V] |
| Neovim | `nvim_set_hl(0, name, { link = ..., default = true })`; `force` overrides even so; `update` merges instead of replacing [V] |
| Emacs | `defface` with display-class specs; customised and theme specs win [V] |
| VS Code | `contributes.colors`: an id with defaults for dark, light, high contrast and high-contrast light, each a colour or another id [V] |
| JetBrains | keys with a fallback key [V] |
| Kakoune, Helix, Sublime | none: plugins use the standard names, or a face based on one (Kakoune); scopes need no registration (Sublime) [V] |

## What a colour scheme is, and switching

- **A script**: Vim and Neovim `colors/NAME.vim` or `.lua`; Emacs
  `deftheme` ... `provide-theme` (Lisp: `load-theme` asks before
  running a theme not shipped); Kakoune `colors/NAME.kak` of `set-face`
  commands [V].
- **Data**: Helix TOML (`[palette]`, `inherits`); VS Code JSON
  (`colors`, `tokenColors`, `semanticTokenColors`); Sublime Text JSON
  (`variables`, `globals`, `rules`, colour functions such as
  `color(var(x) alpha(0.5))`); Zed JSON theme families; zellij KDL; base16
  YAML (`system`, `name`, `author`, `variant`, `palette`) [V].
- **Events**: Vim and Neovim `ColorSchemePre` and `ColorScheme` [V]; VS
  Code `window.onDidChangeActiveColorTheme` [?]; Emacs
  `enable-theme-functions` and `disable-theme-functions` (29.1) [V];
  Helix and Kakoune none [V].
- **What switching leaves**: Vim and Neovim schemes begin with
  `:hi clear`, which resets every group, plugins' included (they define
  theirs again in a `ColorScheme` autocmd) [V]. Kakoune keeps whatever the
  new scheme does not set [V]. Emacs stacks themes: enabling one keeps the
  others enabled, the newest winning (`custom-enabled-themes`) [V].

## User overrides

- Vim and Neovim: `:hi` again in a `ColorScheme` autocmd, the documented
  way to survive switching [V].
- A layer of its own above the theme: VS Code
  `workbench.colorCustomizations` and `editor.tokenColorCustomizations`,
  with per-theme `"[Theme Name]"` blocks [V]; Zed `theme_overrides`
  (per theme) [V]; Sublime Text a file of the scheme's name in
  `Packages/User/`, `variables` and `globals` merged by key, `rules`
  appended [V]; Emacs the `user` theme (customisations) above every
  theme [V].

## Light and dark

- One option: Vim's `'background'` (schemes branch on it; changing it
  reloads the scheme); Neovim detects the terminal's background [V].
- Per style: Emacs display classes (`(background dark)`,
  `(min-colors 88)`, `(class color)`, `(type tty)`) [V].
- Per default: VS Code extension colours (dark, light, high contrast) [V].
- A pair of themes chosen automatically: Helix `[theme] dark, light,
  fallback` (terminal mode 2031) [V]; Zed `{ "mode": "system", "light",
  "dark" }` [V]; zellij `theme_dark`, `theme_light` [V]; VS Code
  `window.autoDetectColorScheme` with preferred light and dark themes
  [?]; kitty `dark-theme.auto.conf` and `light-theme.auto.conf` [?].
- Colours that adapt: Lip Gloss v2 `LightDark(hasDarkBG)` (v1's
  `AdaptiveColor{Light, Dark}` kept in a compat package) [V].

## Per window or buffer

Vim `'winhighlight'` (`'wincolor'` deprecated in favour of it) [V];
Neovim highlight namespaces (`nvim_win_set_hl_ns`, falling back to the
global ones) and `'winhighlight'` [V]; Emacs `face-remap-add-relative`
and `face-remap-set-base`, buffer-local [V]; Kakoune faces in the
`global`, `buffer` and `window` scopes, `unset-face` showing the outer
one again [V]. Helix, VS Code and Zed have none for users [V].

## Formats, alpha, derived colours

- Names, `#rrggbb`, 256-colour indices, the 16 ANSI colours, `default`
  or `NONE` (the terminal's own) are common; Kakoune has no 256-colour
  form (`rgb:`, `rgba:`, the 16 names, `default`) [V].
- Alpha: Neovim `blend` (0-100), Kakoune `rgba:` (blended onto the base),
  Sublime Text `alpha()` [V]; Zed and VS Code 8-digit hex [?]; none in
  Vim, Emacs, Helix, tmux [V].
- Derived colours: Sublime Text colour functions (`blend`, `alpha`,
  `min-contrast`), Textual's shades of each base colour and contrasting
  text [V].

## Pain points often named

- Vim family: one global mutable table; `:hi clear` wipes plugins'
  groups; a plugin forgetting `default` beats the user depending on load
  order; links lost silently; `cterm` and `gui` written twice [V, and
  in Neovim's own advice to use a `ColorScheme` autocmd].
- Inheritance chains hide where a colour comes from: Emacs
  `describe-face`, Neovim `:Inspect` exist for that [V].
- TextMate scopes: which rule wins is hard to predict; naming is loosely
  standardised, so coverage varies by theme [?].
- VS Code's flat ids: hundreds of them, themes miss some (the defaults
  fill in); every id becomes API [?].
- Helix: no partial composition (the first hit wins whole) [V].
- Kakoune: no plugin defaults, so order is the user's problem; the
  effective face (bases, scopes, finals) takes work to read [V].
- Few tokens (Textual, base16, zellij): coherent, but coarse [?].

## Takeaways for temzdf (not decided)

- The present `highlight()` is Vim's `:hi` without links or defaults:
  `link` and a `default` flag (as Neovim's) are the first things
  plugins would need, and reading a group back (`nvim_get_hl`).
- Vim's worst breakage comes from one mutable table that a scheme
  clears. Layers avoid it: plugin defaults, then the scheme, then the
  user's overrides, the later winning; switching a scheme replaces only
  its layer (as VS Code and Emacs's `user` theme do).
- Per-attribute inheritance (Emacs, Kakoune) is the most expressive and
  the hardest to follow: with it comes a way to see where a colour came
  from.
- Light and dark: an option as Vim's `'background'`, or pairs of schemes
  switched by the terminal (mode 2031) or the GUI client's system
  appearance.

## Sources

- Vim: https://vimhelp.org/syntax.txt.html (`:hi`, `attr-list`,
  `:hi-link`, `:hi-default`, `color-schemes`),
  https://vimhelp.org/options.txt.html (`'background'`,
  `'termguicolors'`, `'winhighlight'`),
  https://vimhelp.org/autocmd.txt.html (`ColorScheme`).
- Neovim: https://neovim.io/doc/user/api.html (`nvim_set_hl`,
  `nvim_get_hl`, `nvim_win_set_hl_ns`),
  https://neovim.io/doc/user/treesitter.html,
  https://neovim.io/doc/user/lsp.html (semantic highlights).
- Emacs: https://www.gnu.org/software/emacs/manual/html_node/elisp/Defining-Faces.html,
  .../elisp/Face-Attributes.html, .../elisp/Custom-Themes.html;
  face-remap.el and custom.el in the Emacs source.
- Helix: https://docs.helix-editor.com/themes.html,
  https://github.com/helix-editor/helix/blob/master/helix-view/src/theme.rs.
- Kakoune: https://github.com/mawww/kakoune/blob/master/doc/pages/faces.asciidoc,
  https://github.com/mawww/kakoune/blob/master/doc/pages/commands.asciidoc.
- VS Code: https://code.visualstudio.com/api/extension-guides/color-theme,
  https://code.visualstudio.com/api/references/contribution-points,
  https://code.visualstudio.com/api/language-extensions/semantic-highlight-guide,
  https://code.visualstudio.com/docs/configure/themes.
- Sublime Text: https://www.sublimetext.com/docs/color_schemes.html.
- Zed: https://zed.dev/docs/extensions/themes, https://zed.dev/docs/themes.
- JetBrains: https://plugins.jetbrains.com/docs/intellij/syntax-highlighting-and-error-highlighting.html.
- tmux: tmux(1), STYLES.
- zellij: https://zellij.dev/documentation/themes.html.
- Textual: https://textual.textualize.io/guide/design/.
- Lip Gloss: the README of charmbracelet/lipgloss (v2).
- base16: https://github.com/tinted-theming/home/blob/main/styling.md (v0.4.2).
