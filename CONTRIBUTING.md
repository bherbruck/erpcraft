# Contributing

## A language

English is what the code says and is the only language a change must bring. Every other language
is a set of JSON catalogues, contributed by people who speak it; a catalogue may be incomplete,
and whatever it lacks is shown in English.

**The admin UI.** Its own words are in `ui/src/i18n/en.json`, the source of truth: every key the
UI uses is there. A language is one more file beside it, `ui/src/i18n/<code>.json` (`de.json` is
German), with the same keys and the words translated. Its `language.name` is what the language
switch shows (`Deutsch`), and `language.locale` the locale numbers and dates are written in
(`de-DE`). The file is found when the UI is built; keys it does not have are shown in English, and
`bun run test` prints, per language, the keys it lacks and those en.json no longer has. A
translation keeps `{name}` placeholders as they are. For the date picker's month and day names
in the language, add its date-fns locale to `PICKER_LOCALES` in
`ui/src/components/date-input.tsx` (optional: they are English without it).

**The server.** Labels, help, states and error messages are written in English in each module's
code, and translated by a catalogue beside it: `modules/<module>/i18n/<code>.json` (or
`crates/<crate>/i18n/`), a JSON object from the English text to the translation, such as
`"Customer": "Debitor"`. The kernel's catalogue (`crates/erpcraft-kernel/i18n/`) holds the terms
several modules share. A new language is a file per module, nothing more: each crate's build
embeds every `i18n/<code>.json` it finds (`erpcraft_kernel::catalogues!()`). Error messages keep
their placeholders (`{code}`, `{}`, a trigger's `%`) as they are, in any order; a test fails when a
translation drops or invents one.

To try a catalogue without building, point `ERPCRAFT_I18N_DIR` at a folder laid out as
`<module>/<code>.json` (`sales/nl.json`, `kernel/nl.json` for the shared terms) and restart the
server: those files are read at startup, add their language, and replace the built-in translation
of any text they have. Ask for the language with `?locale=<code>` or `Accept-Language`.

What each language lacks is reported, never failed:

```sh
cargo test -p erpcraft-server --test translations --test error_translations -- --nocapture coverage
# with ERPCRAFT_MISSING_LABELS=/tmp/labels and ERPCRAFT_MISSING_MESSAGES=/tmp/messages,
# the missing texts are written to /tmp/labels.<code> and /tmp/messages.<code> as JSON
```

To see the UI in a language: `ERPCRAFT_E2E_LANGUAGE=<code> bun run e2e sign-in lists documents`
drives it in that language, reading the UI's words from its catalogue.

## Dependencies

erpcraft is Apache-2.0, so every dependency must carry a permissive licence. All cryptography goes
through one backend, aws-lc-rs: `ring`, OpenSSL and `native-tls` are banned. `deny.toml` holds both
rules; check them with [cargo-deny](https://github.com/EmbarkStudios/cargo-deny) before adding or
upgrading a crate:

```sh
cargo install --locked cargo-deny   # once
cargo deny check licenses bans
cargo tree -i ring                  # must print nothing
```

When a crate offers a choice of crypto backend, pick its `aws-lc-rs` feature. A new licence goes into
`allow` only if it is permissive. A weak-copyleft licence such as MPL-2.0 goes in as a per-crate
exception instead, so it can't spread.
