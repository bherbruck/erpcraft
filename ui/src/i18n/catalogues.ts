// The UI's own words, one JSON catalogue per language in this folder: `en.json` is the source of
// truth and names every key; `de.json` and any other `<code>.json` beside it is found when the
// app is built and offered in the language switch. A catalogue may lack keys: each missing word is
// shown in English. Its `language.name` is what the switch shows, and `language.locale` the locale
// numbers and dates are written in (empty: the browser's own).
//
// Labels of fields, entities, document types, states and the text of errors come from the server,
// in its own catalogues (`i18n/<code>.json` beside each module), and are not here.

import en from "./en.json";

export type MessageKey = keyof typeof en;
export type Messages = Record<MessageKey, string>;

export const ENGLISH: Messages = en;

const KEYS = Object.keys(ENGLISH) as MessageKey[];

/** A catalogue as read: only English's keys, only strings, English where it has none. */
export function complete(read: unknown): Messages {
  const words: Messages = { ...ENGLISH };
  if (typeof read !== "object" || read === null) return words;
  const given = read as Record<string, unknown>;
  for (const key of KEYS) {
    const value = given[key];
    if (typeof value === "string" && value !== "") words[key] = value;
  }
  return words;
}

function found(): Record<string, Messages> {
  let files: Record<string, unknown> = {};
  try {
    // Vite replaces this with every catalogue of the folder. Outside Vite (the unit tests under
    // bun) it does not exist, and only English is known.
    files = import.meta.glob("./*.json", { eager: true, import: "default" });
  } catch {
    files = {};
  }
  const all: Record<string, Messages> = { en: ENGLISH };
  for (const [path, read] of Object.entries(files)) {
    const code = /^\.\/([A-Za-z0-9-]+)\.json$/.exec(path)?.[1];
    if (code && code !== "en") all[code] = complete(read);
  }
  return all;
}

/** Every language there is a catalogue for, by its code (the file's name). */
export const CATALOGUES: Record<string, Messages> = found();
