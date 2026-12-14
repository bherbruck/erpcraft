import { expect, test } from "bun:test";
import { readdirSync, readFileSync } from "node:fs";
import { resolve } from "node:path";
import { complete, ENGLISH } from "./catalogues";

test("a catalogue lacking a word shows it in English, and keeps only English's keys", () => {
  const words = complete({ "action.save": "Speichern", "action.cancel": 3, "no.such.key": "x", "action.close": "" });
  expect(words["action.save"]).toBe("Speichern");
  expect(words["action.cancel"]).toBe(ENGLISH["action.cancel"]);
  expect(words["action.close"]).toBe(ENGLISH["action.close"]);
  expect("no.such.key" in words).toBe(false);
  expect(complete(null)).toEqual(ENGLISH);
});

// Coverage of each language, for its translators: printed, never failed, since a catalogue may
// be incomplete. Every catalogue must still be a JSON object with a name.
test("every catalogue is an object with a name; what each lacks is reported", () => {
  const folder = import.meta.dir;
  const keys = Object.keys(ENGLISH);
  for (const file of readdirSync(folder).filter((name) => name.endsWith(".json") && name !== "en.json")) {
    const read: unknown = JSON.parse(readFileSync(resolve(folder, file), "utf8"));
    expect(typeof read === "object" && read !== null && !Array.isArray(read)).toBe(true);
    const given = read as Record<string, unknown>;
    expect(typeof given["language.name"]).toBe("string");
    const missing = keys.filter((key) => typeof given[key] !== "string" || given[key] === "");
    const unknown = Object.keys(given).filter((key) => !(key in ENGLISH));
    console.log(
      `${file}: ${keys.length - missing.length} of ${keys.length} words` +
        (missing.length ? `; missing: ${missing.join(", ")}` : "") +
        (unknown.length ? `; not in en.json (no longer used): ${unknown.join(", ")}` : ""),
    );
  }
});
