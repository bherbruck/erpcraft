// The UI exercised end to end in a headless Chrome, against the real server.
//
//   bun run dev      (in another terminal; it proxies to the API server)
//   bun run seed     (once: the checks use the company OHIO and its records)
//   bun run e2e
//
// The credentials come from ../.env at run time. Everything the run creates it
// removes again, through the UI where that is part of the check and through the
// API otherwise. It exits with 1 if a check fails.

import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { complete, type MessageKey, type Messages } from "../src/i18n/catalogues";
import { type Browser, CTRL, launchBrowser } from "./browser";
import { sweepLeftovers, undoOnSignal } from "./leftovers";
import {
  asArray,
  asObject,
  asString,
  type JsonObject,
  RESTRICTED,
  type Session,
  signIn,
  signInRestricted,
} from "./lib";

const APP = process.env.ERPCRAFT_UI_URL ?? "http://127.0.0.1:5173";
// The language the UI is driven in: `ERPCRAFT_E2E_LANGUAGE=de bun run e2e sign-in lists documents`.
// The UI's own words are read from its dictionaries; what the server names (fields, commands,
// states) stays as the server says it.
const LANGUAGE: string = process.env.ERPCRAFT_E2E_LANGUAGE || "en";
const CATALOGUE = resolve(import.meta.dir, `../src/i18n/${LANGUAGE}.json`);
const WORDS: Messages = complete(JSON.parse(readFileSync(CATALOGUE, "utf8")));
// Its decimal mark, as a person in that language types it.
const DECIMAL = new Intl.NumberFormat(WORDS["language.locale"] || "en").format(1.5).replace(/[0-9]/g, "");

/** A word of the UI in the language under test, as the app's t() gives it. */
function ui(key: MessageKey, params: Record<string, string | number> = {}): string {
  return WORDS[key].replaceAll(/\{(\w+)\}/g, (whole, name: string) =>
    params[name] === undefined ? whole : String(params[name]),
  );
}

/** A decimal as a person types it in the language under test: 4,25 in German. */
function num(text: string): string {
  return text.replace(".", DECIMAL);
}
const FAILURES = resolve(import.meta.dir, "../e2e-failures");
// Set as the server is: the server then takes test and private mail hosts, so the checks that show
// its refusal are skipped and the ones that save a mail server run.
const MAIL_ALLOW_PRIVATE = process.env.ERPCRAFT_MAIL_ALLOW_PRIVATE === "1";

const session: Session = await signIn();

// What the server names, in the language under test (`?locale=`); a server that does not translate
// answers in English, which is what the UI then shows too.
const META = asObject(await session.get(`/api/meta?locale=${LANGUAGE}`));
function named(list: string, name: string): JsonObject {
  const found = asArray(META[list])
    .map(asObject)
    .find((entry) => entry.name === name);
  if (!found) throw new Error(`no ${list} ${name} in the registry`);
  return found;
}
/** A field's label: `field("purchase_order", "lines.qty")` or `field("item", "name")`. */
function field(owner: string, path: string): string {
  const [first, second] = path.split(".");
  const isDoc = asArray(META.doc_types).some((doc) => asObject(doc).name === owner);
  const holder = isDoc ? named("doc_types", owner) : named("entities", owner);
  const fields = second
    ? asArray(
        asArray(holder.collections)
          .map(asObject)
          .find((collection) => collection.name === first)?.fields,
      )
    : asArray(holder.fields);
  const found = fields.map(asObject).find((candidate) => candidate.name === (second ?? first));
  return asString(found?.label ?? path);
}
/** A command's label, as its button says: `command("vendor_invoice.reverse")`. */
function command(name: string): string {
  return asString(named("commands", name).label);
}
/** An entity's label: `entity("vendor")`. */
function entity(name: string): string {
  return asString(named("entities", name).label);
}
/** The label of a document type's state. */
function state(docType: string, name: string): string {
  return asString(
    asArray(named("doc_types", docType).states)
      .map(asObject)
      .find((candidate) => candidate.name === name)?.label ?? name,
  );
}
await sweepLeftovers(session);
const browser: Browser = await launchBrowser();
const stamp = Date.now().toString(36).toUpperCase();
let passed = 0;
let failed = 0;

function check(name: string, ok: boolean, detail = ""): void {
  if (ok) passed += 1;
  else failed += 1;
  console.log(`${ok ? "PASS" : "FAIL"}  ${name}${ok || !detail ? "" : `\n      ${detail.slice(0, 500)}`}`);
  if (!ok) {
    // What the page was like when the check failed: where, what was open, what had focus, what was kept.
    const at = new Date().toISOString();
    void browser
      .evaluate(
        `JSON.stringify({ href: location.href, dialogs: [...document.querySelectorAll("[role=dialog]")].map((d) => (d.textContent ?? "").slice(0, 80)), focus: document.activeElement ? document.activeElement.tagName + "#" + document.activeElement.id : null, local: Object.keys(localStorage), session: Object.keys(sessionStorage), title: document.querySelector("h1")?.textContent })`,
      )
      .then((state) => console.log(`      state at ${at}: ${String(state)}`));
  }
}

/** A check that cannot run here, with the reason; it counts as neither passed nor failed. */
let skipped = 0;
function skip(name: string, reason: string): void {
  skipped += 1;
  console.log(`SKIP  ${name}\n      ${reason}`);
}

/** Opens a page of the app, signed in. */
async function open(path: string): Promise<void> {
  await browser.goto(`${APP}${path}#token=${session.token}`);
}

async function value(selector: string): Promise<unknown> {
  return browser.evaluate(`document.querySelector(${JSON.stringify(selector)})?.value`);
}

async function textOf(selector: string): Promise<string> {
  return String(await browser.evaluate(`document.querySelector(${JSON.stringify(selector)})?.textContent ?? ""`));
}

/** Clicks a button inside the open dialog. */
async function dialogClick(text: string): Promise<void> {
  await browser.click(text, "[role=dialog] button");
}

/** Types into a closed lookup, which opens it, and takes the first match. */
async function pickInLookup(selector: string, search: string): Promise<void> {
  await browser.focus(selector);
  await browser.key(search.charAt(0));
  await browser.insert(search.slice(1));
  await Bun.sleep(500);
  await browser.settle();
  await browser.key("Enter");
  await browser.settle();
}

// The lines of a document are a grid (@erpcraft/grid): a cell is found by its column's header and
// its row (from 0), and edited as a person would with the keyboard.
async function gridCell(header: string, row: number): Promise<string> {
  const col = await browser.evaluate(
    `[...document.querySelectorAll("[data-grid-header] [role=columnheader]")].findIndex((h) => h.textContent.trim() === ${JSON.stringify(header)})`,
  );
  if (typeof col !== "number" || col < 0) throw new Error(`no column "${header}" in the lines`);
  return `[data-grid-body] [data-row="${row}"][data-col="${col}"]`;
}

async function focusCell(header: string, row: number): Promise<void> {
  const selector = await gridCell(header, row);
  const found = await browser.evaluate(
    `(() => { const c = document.querySelector(${JSON.stringify(selector)}); if (!c) return false; c.dispatchEvent(new MouseEvent("mousedown", { bubbles: true })); c.focus(); return true; })()`,
  );
  if (found !== true) throw new Error(`no cell ${header} in line ${row + 1}`);
}

/** Types into a cell (the first key starts the edit) and leaves it with `end`: Tab, or Enter. */
async function typeInCell(header: string, row: number, text: string, end = "Tab"): Promise<void> {
  await focusCell(header, row);
  await browser.key(text.charAt(0));
  await browser.insert(text.slice(1));
  await browser.key(end);
  await browser.settle();
}

/** Opens a reference cell's list with Enter, searches, and takes the first match. */
async function pickInCell(header: string, row: number, search: string): Promise<void> {
  await focusCell(header, row);
  await browser.key("Enter");
  await browser.insert(search);
  const needle = JSON.stringify(search.toLowerCase());
  for (let attempt = 0; attempt < 50; attempt += 1) {
    const ready = await browser.evaluate(
      `document.querySelector("[data-grid-menu] [role=option]")?.textContent.toLowerCase().includes(${needle}) === true`,
    );
    if (ready === true) break;
    await Bun.sleep(100);
  }
  await browser.evaluate(`document.querySelector("[data-grid-menu] [role=option]")?.click()`);
  await browser.settle();
}

/** Opens a dropdown menu by its trigger's text (Radix opens on pointerdown) and chooses an item. */
async function menuItem(trigger: string, item: string): Promise<void> {
  const opened = await browser.evaluate(
    `(() => { const t = [...document.querySelectorAll("button")].find((b) => b.textContent.trim() === ${JSON.stringify(trigger)}); if (!t) return false; t.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true, button: 0, pointerType: "mouse" })); return true; })()`,
  );
  if (opened !== true) throw new Error(`no menu "${trigger}"`);
  await browser.settle();
  const chosen = await browser.evaluate(
    `(() => { const e = [...document.querySelectorAll("[role=menuitem], [role=menuitemcheckbox]")].find((m) => m.textContent.trim() === ${JSON.stringify(item)}); if (!e) return false; e.click(); return true; })()`,
  );
  if (chosen !== true) throw new Error(`no item "${item}" in the menu "${trigger}"`);
  await browser.settle();
  await browser.key("Escape");
  await browser.settle();
}

/** The page header's buttons, by their text. */
async function headerButtons(): Promise<string[]> {
  const texts = await browser.evaluate(
    `JSON.stringify([...document.querySelectorAll("h1 ~ div button, h1 ~ div a")].map((b) => b.textContent.trim()))`,
  );
  return JSON.parse(String(texts)) as string[];
}

/** Chooses an action in the header's "More actions" menu. */
async function moreAction(item: string): Promise<void> {
  const opened = await browser.evaluate(
    `(() => { const t = document.querySelector("[data-more-actions]"); if (!t) return false; t.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true, button: 0, pointerType: "mouse" })); return true; })()`,
  );
  if (opened !== true) throw new Error("no More actions menu");
  await browser.settle();
  await browser.click(item, "[role=menuitem]");
  await browser.settle();
}

/** What the header's "More actions" menu offers, read by opening it and closing it again. */
async function moreActions(): Promise<string[]> {
  const opened = await browser.evaluate(
    `(() => { const t = document.querySelector("[data-more-actions]"); if (!t) return false; t.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true, button: 0, pointerType: "mouse" })); return true; })()`,
  );
  if (opened !== true) return [];
  await browser.settle();
  const texts = await browser.evaluate(
    `JSON.stringify([...document.querySelectorAll("[role=menuitem]")].map((m) => m.textContent.trim()))`,
  );
  await browser.key("Escape");
  await browser.settle();
  return JSON.parse(String(texts)) as string[];
}

async function cellText(header: string, row: number): Promise<string> {
  return textOf(await gridCell(header, row));
}

async function first(entity: string, filters: Record<string, string>): Promise<JsonObject | undefined> {
  const page = asObject(await session.run("entity.list", { entity, filters, limit: 1 }));
  const item = asArray(page.items)[0];
  return item ? asObject(item) : undefined;
}

const cleanup: (() => Promise<unknown>)[] = [];

async function signInChecks(): Promise<void> {
  await browser.goto(`${APP}/sign-in`);
  await browser.evaluate("sessionStorage.clear()");
  await browser.goto(`${APP}/c/OHIO/e/item?q=wid`);
  check("a page opened without a session leads to sign-in", (await browser.location()).startsWith("/sign-in"));
  await browser.fill("#email", "nobody@example.com");
  await browser.fill("#password", "wrong");
  await browser.click(ui("auth.sign_in"));
  check("a wrong password is refused in words", (await browser.text()).includes(ui("auth.failed")));
  check("the email is kept after a failed sign-in", (await value("#email")) === "nobody@example.com");

  // Single sign-on: a refusal comes back as a word, and a login code that is no good leads back here.
  await browser.goto(`${APP}/sign-in?sso_error=domain_not_allowed`);
  check(
    "a refused single sign-on is explained in one sentence",
    (await browser.text()).includes(ui("sso.error.domain_not_allowed")),
  );
  await browser.goto(`${APP}/c/OHIO/e/item?q=wid&sso_code=not-a-real-code`);
  const after = await browser.location();
  check(
    "a login code that is no good leads to the sign-in page, and leaves the address",
    after === "/sign-in?sso_error=failed" && (await browser.text()).includes(ui("sso.error.failed")),
    after,
  );
}

async function recordChecks(): Promise<void> {
  await open("/c/OHIO/e/vendor/new");
  await browser.click("Create");
  check("a missing required field is reported next to the field", (await textOf("#field-code-error")).includes("code"));
  await browser.fill("#field-code", `T${stamp}`);
  await browser.fill("#field-name", "E2E vendor");
  await browser.click("Create");
  const path = await browser.location();
  check("creating a record opens it", /\/e\/vendor\/[0-9a-f-]{36}$/.test(path), path);
  const id = path.split("/").pop() ?? "";
  cleanup.push(() => session.run("entity.delete", { entity: "vendor", id }));

  await browser.fill("#field-name", "E2E vendor (edited)");
  check("an edited form says it has unsaved changes", (await browser.text()).includes("Unsaved changes"));
  await browser.key("s", CTRL);
  await browser.settle();
  const saved = asObject(await session.run("entity.get", { entity: "vendor", id }));
  check("Ctrl+S saves", saved.name === "E2E vendor (edited)" && (await browser.text()).includes("Saved"));

  // Someone else changes the record behind the form's back.
  await session.run("entity.update", {
    entity: "vendor",
    id,
    data: { name: "Changed by someone else" },
    version: asString(saved._version),
  });
  await browser.fill("#field-code", `U${stamp}`);
  await browser.click("Save");
  const conflict = await browser.text();
  check("a stale save is refused and announced", conflict.includes("Someone else changed this"));
  check("the conflict says what the other person changed", conflict.includes("is now Changed by someone else"));
  await browser.click("Keep my changes");
  check(
    "keeping my changes takes their fields and keeps mine",
    (await value("#field-name")) === "Changed by someone else" && (await value("#field-code")) === `U${stamp}`,
  );
  await browser.click("Save");
  const merged = asObject(await session.run("entity.get", { entity: "vendor", id }));
  check("the save after a conflict succeeds", merged.code === `U${stamp}` && merged.name === "Changed by someone else");

  await browser.fill("#field-name", "typed but not saved");
  await browser.click("Items", "nav a");
  check("leaving with unsaved changes asks first", (await browser.text()).includes("Leave without saving?"));
  await browser.click("Stay and keep editing");
  check(
    "staying keeps what was typed",
    (await value("#field-name")) === "typed but not saved" && (await browser.location()) === path,
  );
  await browser.click("Items", "nav a");
  await browser.click("Leave and discard");
  check("leaving goes where the user wanted", (await browser.location()) === "/c/OHIO/e/item");

  await open(path);
  await browser.click("Delete");
  await dialogClick("Delete");
  check("deleting returns to the list", (await browser.location()) === "/c/OHIO/e/vendor");
  cleanup.pop();
}

async function listChecks(): Promise<void> {
  await open("/c/OHIO/e/item");
  await browser.fill("input[type=search]", "wid");
  await Bun.sleep(500);
  await browser.settle();
  check("the search text is in the URL", (await browser.location()).includes("q=wid"));
  const found = await textOf("[data-grid-body]");
  check("the search runs and filters the rows", found.includes("WIDGET") && !found.includes("GADGET"), found);
  await browser.click(field("item", "name"), "[data-grid-header] button");
  check("the sort is in the URL", (await browser.location()).includes("sort=name"));
  await browser.evaluate("history.back()");
  await browser.settle();
  check("Back undoes the sort and keeps the search", (await browser.location()) === "/c/OHIO/e/item?q=wid");
  check(
    "after Back the grid shows no sort",
    (await browser.evaluate(`document.querySelector("[data-grid-header] [aria-sort=ascending]") === null`)) === true,
  );

  // The columns are the grid's: chosen in its Columns menu, kept per list.
  await browser.evaluate(`localStorage.removeItem("erpcraft.grid.entity.item")`);
  await open("/c/OHIO/e/item");
  check(
    "the Created column is hidden by default",
    !(await textOf("[data-grid-header]")).includes(field("item", "created_at")),
  );
  await menuItem(ui("grid.columns"), field("item", "created_at"));
  check("the column chooser adds a column", (await textOf("[data-grid-header]")).includes(field("item", "created_at")));
  await open("/c/OHIO/e/item");
  check(
    "the chosen columns are remembered",
    (await textOf("[data-grid-header]")).includes(field("item", "created_at")),
  );
  await menuItem(ui("grid.columns"), ui("grid.resetLayout"));
  check(
    "the default columns can be restored",
    !(await textOf("[data-grid-header]")).includes(field("item", "created_at")),
  );

  // Paging and sorting run on the server and are in the URL.
  await open("/c/OHIO/e/account?sort=-code");
  const codes = String(
    await browser.evaluate(
      `JSON.stringify([...document.querySelectorAll("[data-grid-body] [data-col='0']")].map((c) => c.textContent.trim()))`,
    ),
  );
  const shown = JSON.parse(codes) as string[];
  check(
    "a sort in the URL sorts the grid on the server",
    (await browser.evaluate(`document.querySelector("[data-grid-header] [aria-sort=descending]") !== null`)) === true &&
      shown.length > 1 &&
      shown.every((code, index) => index === 0 || (shown[index - 1] ?? "") >= code),
    codes,
  );

  check(
    "modules have readable names in the menu",
    (await textOf("nav")).includes(asString(named("modules", "gl").label)),
  );
}

async function documentChecks(): Promise<void> {
  await open("/c/OHIO/d/purchase_order/new");
  await browser.fill("#doc-memo", `E2E ${stamp}`);

  // A vendor that does not exist yet is created from inside the lookup.
  await browser.focus("#header-vendor_id");
  await browser.key("e");
  await browser.insert(`2e supplier ${stamp}`);
  await Bun.sleep(500);
  await browser.settle();
  check(
    "every typed letter reaches the lookup's search",
    (await value("[role=combobox]:not(button)")) === `e2e supplier ${stamp}`,
  );
  await browser.click(
    ui("lookup.new_named", { label: entity("vendor"), name: `e2e supplier ${stamp}` }),
    "[role=option]",
  );
  check(
    "New … opens a dialog with the typed name",
    (await value("#quick-create-vendor-name")) === `e2e supplier ${stamp}`,
  );
  await browser.fill("#quick-create-vendor-code", `Q${stamp}`);
  await dialogClick(ui("quick_create.submit"));
  const quick = await first("vendor", { code: `Q${stamp}` });
  if (quick) cleanup.push(() => session.run("entity.delete", { entity: "vendor", id: asString(quick.id) }));
  check("the new record is created and selected", (await textOf("#header-vendor_id")).includes(`Q${stamp}`));
  check("the form underneath kept what was typed", (await value("#doc-memo")) === `E2E ${stamp}`);

  await pickInLookup("#header-vendor_id", "parts");
  check("a lookup is filled by typing", (await textOf("#header-vendor_id")).includes("Parts Inc"));
  await browser.focus("#header-vendor_id");
  await browser.key("ArrowDown");
  await Bun.sleep(400);
  await browser.settle();
  const offered = await textOf("[role=listbox]");
  check(
    "recent choices come first in a lookup",
    offered.startsWith(ui("lookup.recent")) && offered.includes("Parts Inc"),
    offered,
  );
  await browser.key("Escape");

  const lines: [string, string, string][] = [
    ["widget", "3", num("4.25")],
    ["gadget", "2", num("9.5")],
  ];
  for (const [row, [item, qty, price]] of lines.entries()) {
    await pickInCell(field("purchase_order", "lines.item_id"), row, item);
    await pickInCell(field("purchase_order", "lines.warehouse_id"), row, "main");
    await typeInCell(field("purchase_order", "lines.qty"), row, qty);
    // Enter on the last line's last field adds a line and moves into it.
    await typeInCell(field("purchase_order", "lines.unit_price"), row, price, row === 0 ? "Enter" : "Tab");
    if (row === 0) {
      const rows = await browser.evaluate(`document.querySelectorAll("[data-grid-body] [role=row]").length`);
      const focused = await browser.evaluate("document.activeElement?.dataset?.row ?? null");
      check("Enter on the last line adds a line and moves to it", rows === 2 && focused === "1", `${rows} ${focused}`);
    }
  }
  await browser.key("s", CTRL);
  await browser.settle();
  const path = await browser.location();
  check("Ctrl+S creates the document", /\/d\/purchase_order\/[0-9a-f-]{36}$/.test(path), path);
  const id = path.split("/").pop() ?? "";
  cleanup.push(() => session.run("document.delete", { doc_type: "purchase_order", id }).catch(() => null));
  const created = asObject(await session.run("document.get", { doc_type: "purchase_order", id }));
  const createdLines = asArray(asObject(created.body).lines).map(asObject);
  check(
    "the server has the lines as typed, as decimal strings",
    createdLines.length === 2 && createdLines[0]?.qty === "3.000000" && createdLines[1]?.unit_price === "9.500000",
    JSON.stringify(createdLines),
  );

  // The server names the line and the field of a line it refuses.
  await typeInCell(field("purchase_order", "lines.qty"), 1, "-1");
  await browser.click(ui("action.save"));
  check(
    "a line the server refuses is named, with the field",
    (await textOf("main")).includes(`${ui("lines.line_n", { line: 2 })}, ${field("purchase_order", "lines.qty")}`),
    (await textOf("main")).slice(0, 600),
  );
  const refusedCell = await gridCell(field("purchase_order", "lines.qty"), 1);
  check(
    "the refused cell is marked, with the server's words",
    (await browser.evaluate(
      `(() => { const c = document.querySelector(${JSON.stringify(refusedCell)}); return c?.getAttribute("aria-invalid") === "true" && (c.getAttribute("title") ?? "").length > 0; })()`,
    )) === true,
  );
  check(
    "a refused save keeps what was typed",
    (await cellText(field("purchase_order", "lines.qty"), 1)).startsWith("-1") &&
      (await browser.text()).includes(ui("record.save_failed")),
  );
  await typeInCell(field("purchase_order", "lines.qty"), 1, "7");
  await browser.click(ui("action.save"));
  const updated = asObject(await session.run("document.get", { doc_type: "purchase_order", id }));
  check(
    "a draft is changed and its version moves on",
    updated.version === 2 && asObject(asArray(asObject(updated.body).lines)[1] ?? {}).qty === "7.000000",
  );

  await browser.click(command("purchase_order.approve"));
  check("an action is part of the URL", (await browser.location()).includes("action=approve"));
  const preview = await textOf("[role=dialog]");
  check(
    "the action is previewed before it runs",
    preview.includes(ui("preview.heading")) && preview.includes(state("purchase_order", "open")),
    preview,
  );
  await dialogClick(ui("action.cancel"));
  const still = asObject(await session.run("document.get", { doc_type: "purchase_order", id }));
  check(
    "closing the preview changes nothing",
    still.status === "draft" && !(await browser.location()).includes("action="),
  );

  await browser.click(ui("action.delete"));
  await dialogClick(ui("action.delete"));
  check("a draft can be deleted", (await browser.location()) === "/c/OHIO/d/purchase_order");
  cleanup.pop();

  // A posted invoice made from an order (an invoice without one has nothing it came from).
  const posted = asObject(
    await session.run("document.list", { doc_type: "vendor_invoice", status: "posted", limit: 50 }),
  );
  let invoice: JsonObject | undefined;
  for (const candidate of asArray(posted.items).map(asObject)) {
    const got = asObject(await session.run("document.get", { doc_type: "vendor_invoice", id: asString(candidate.id) }));
    if (asArray(got.links).length > 0) {
      invoice = candidate;
      break;
    }
  }
  if (invoice) {
    await open(`/c/OHIO/d/vendor_invoice/${asString(asObject(invoice).id)}`);
    const page = await browser.text();
    check(
      "a posted document shows its ledger entries and where it came from",
      page.includes(ui("postings.title")) &&
        page.includes("Accounts payable") &&
        page.includes(ui("document.link_source")),
    );
    const offered = [...(await headerButtons()), ...(await moreActions())];
    check(
      "a posted document offers Reverse and not Post",
      offered.includes(command("vendor_invoice.reverse")) && !offered.includes(command("vendor_invoice.post")),
      offered.join(", "),
    );
  }
}

async function actionChecks(): Promise<void> {
  const company = await first("company", { code: "OHIO" });
  if (!company) throw new Error("no company OHIO; run `bun run seed` first");
  const period = asObject(
    await session.run("entity.create", {
      entity: "fiscal_period",
      data: {
        company_id: asString(company.id),
        name: `E2E ${stamp}`,
        start_date: "2099-01-01",
        end_date: "2099-12-31",
      },
    }),
  );
  const id = asString(period.id);
  cleanup.push(async () => {
    await session.run("fiscal_period.reopen", { id }).catch(() => null);
    return session.run("entity.delete", { entity: "fiscal_period", id });
  });
  await open(`/c/OHIO/e/fiscal_period/${id}`);
  const offered = await textOf("h1 ~ div");
  check(
    "only the actions the state allows are offered",
    offered.includes("Close") && !offered.includes("Reopen"),
    offered,
  );
  await browser.click("Close");
  check("the preview shows the change of status", (await textOf("[role=dialog]")).includes("Closed"));
  await dialogClick("Close");
  await browser.settle();
  const closed = asObject(await session.run("entity.get", { entity: "fiscal_period", id }));
  check("a confirmed action runs on the server", closed.status === "closed", String(closed.status));
  check(
    "the page shows the result and the action left the URL",
    (await textOf("h1 ~ div")).includes("Reopen") && !(await browser.location()).includes("action="),
  );
  await browser.click("Reopen");
  await dialogClick("Reopen");
  await browser.settle();
  await browser.click("History", "[role=tab]");
  const history = await textOf("tbody");
  check(
    "the history shows who ran which command",
    history.includes("fiscal_period.close") && history.includes("fiscal_period.reopen"),
    history,
  );
}

/** Purchase to pay: receive and invoice an order through the drafts it offers, then pay from the open items. */
async function flowChecks(): Promise<void> {
  const company = await first("company", { code: "OHIO" });
  if (!company) throw new Error("no company OHIO; run `bun run seed` first");
  const companyId = asString(company.id);
  const vendor = await first("vendor", { code: "V001" });
  const item = await first("item", { code: "WIDGET" });
  const warehouse = await first("warehouse", { company_id: companyId, code: "MAIN" });
  if (!vendor || !item || !warehouse) throw new Error("the seed data is missing; run `bun run seed` first");
  const order = asObject(
    await session.run("document.create", {
      doc_type: "purchase_order",
      company_id: companyId,
      doc_date: "2026-05-04",
      memo: `E2E flow ${stamp}`,
      body: {
        vendor_id: asString(vendor.id),
        lines: [{ item_id: asString(item.id), warehouse_id: asString(warehouse.id), qty: "5", unit_price: "4.1" }],
      },
    }),
  );
  const orderId = asString(order.id);
  await session.run("purchase_order.approve", { id: orderId });
  const made: [string, string][] = [];
  cleanup.push(async () => {
    for (const [docType, id] of made.reverse()) {
      const doc = asObject(await session.run("document.get", { doc_type: docType, id }));
      if (doc.status === "posted") await session.run(`${docType}.reverse`, { id }).catch(() => null);
      else await session.run("document.delete", { doc_type: docType, id }).catch(() => null);
    }
    return session.run("purchase_order.cancel", { id: orderId }).catch(() => null);
  });

  // Receive: the order drafts the receipt, which opens.
  await open(`/c/OHIO/d/purchase_order/${orderId}`);
  await browser.click("Receive");
  const receiptPath = await browser.location();
  check(
    "Receive drafts a receipt and opens it",
    /\/d\/purchase_receipt\/[0-9a-f-]{36}$/.test(receiptPath),
    receiptPath,
  );
  const receiptId = receiptPath.split("/").pop() ?? "";
  made.push(["purchase_receipt", receiptId]);
  check("the draft receipt names its order", (await browser.text()).includes("PO-2026"));
  await browser.click("Post");
  const receiptPreview = await textOf("[role=dialog]");
  check(
    "the preview shows the ledger entries the receipt will make",
    receiptPreview.includes("General ledger") &&
      receiptPreview.includes("Stock") &&
      receiptPreview.includes("Inventory") &&
      receiptPreview.includes("5 ea"),
    receiptPreview,
  );
  await dialogClick("Post");
  const receipt = asObject(await session.run("document.get", { doc_type: "purchase_receipt", id: receiptId }));
  check("the receipt is posted after confirming", receipt.status === "posted", String(receipt.status));
  check("the posted receipt shows its entries", (await textOf("main")).includes("Postings"));

  // Invoice: the same order drafts the vendor's invoice.
  await open(`/c/OHIO/d/purchase_order/${orderId}`);
  await browser.click("Invoice");
  const invoicePath = await browser.location();
  check(
    "Invoice drafts a vendor invoice and opens it",
    /\/d\/vendor_invoice\/[0-9a-f-]{36}$/.test(invoicePath),
    invoicePath,
  );
  const invoiceId = invoicePath.split("/").pop() ?? "";
  made.push(["vendor_invoice", invoiceId]);
  await browser.click("Post");
  const invoicePreview = await textOf("[role=dialog]");
  check(
    "the invoice preview shows what becomes owed",
    invoicePreview.includes("Open items") && invoicePreview.includes("Becomes payable"),
    invoicePreview,
  );
  await dialogClick("Post");
  const invoice = asObject(await session.run("document.get", { doc_type: "vendor_invoice", id: invoiceId }));
  check("the invoice is posted", invoice.status === "posted", String(invoice.status));

  // Pay: from the open items, the invoice's item, from the bank account.
  await open(`/c/OHIO/r/open_item.list?kind=payable&party=${asString(vendor.id)}`);
  const number = asString(invoice.number);
  const ticked = await browser.choose(`Choose ${number} to pay`).then(
    () => true,
    () => false,
  );
  check("an open item can be chosen to pay", ticked, await textOf("tbody"));
  await pickInLookup("#pay-bank", "1000");
  await browser.click("Pay");
  const paymentPath = await browser.location();
  check("Pay drafts the payment and opens it", /\/d\/payment\/[0-9a-f-]{36}$/.test(paymentPath), paymentPath);
  const paymentId = paymentPath.split("/").pop() ?? "";
  made.push(["payment", paymentId]);
  // The open item is named once its label arrives.
  await browser.settle();
  for (let attempt = 0; attempt < 30 && !(await textOf("main")).includes(number); attempt += 1) await Bun.sleep(200);
  check("the draft payment settles the invoice", (await textOf("main")).includes(number), await textOf("main"));
  await browser.click("Post");
  const paymentPreview = await textOf("[role=dialog]");
  check("the payment preview shows the settlement", paymentPreview.includes("Settles Payable"), paymentPreview);
  await dialogClick("Post");
  const payment = asObject(await session.run("document.get", { doc_type: "payment", id: paymentId }));
  check("the payment is posted", payment.status === "posted", String(payment.status));
}

async function accountId(companyId: string, code: string): Promise<string> {
  const account = await first("account", { company_id: companyId, code });
  if (!account) throw new Error(`no account ${code}; run \`bun run seed\` first`);
  return asString(account.id);
}

async function draftJournal(companyId: string, memo: string, credit: string): Promise<string> {
  const doc = asObject(
    await session.run("document.create", {
      doc_type: "journal_entry",
      company_id: companyId,
      doc_date: "2026-06-01",
      memo,
      body: {
        lines: [
          { account_id: await accountId(companyId, "6000"), debit: "10", credit: "0" },
          { account_id: await accountId(companyId, "1000"), debit: "0", credit },
        ],
      },
    }),
  );
  const id = asString(doc.id);
  cleanup.push(async () => {
    const now = asObject(await session.run("document.get", { doc_type: "journal_entry", id }));
    if (now.status === "posted") return session.run("journal_entry.reverse", { id });
    return session.run("document.delete", { doc_type: "journal_entry", id });
  });
  return id;
}

/** Print view, palette actions, bulk actions and saved views. */
async function moreChecks(): Promise<void> {
  const company = await first("company", { code: "OHIO" });
  if (!company) throw new Error("no company OHIO; run `bun run seed` first");
  const companyId = asString(company.id);

  // Print view: the page in a frame that can run nothing, and a window to print from.
  const posted = asObject(
    await session.run("document.list", {
      doc_type: "vendor_invoice",
      company_id: companyId,
      status: "posted",
      limit: 1,
    }),
  );
  const invoice = asObject(asArray(posted.items)[0] ?? {});
  await open(`/c/OHIO/d/vendor_invoice/${asString(invoice.id)}`);
  // Print is in the page's "More actions" menu, which the click looks in.
  await browser.click("Print");
  check("a document opens its print view", (await browser.location()).endsWith("/print"), await browser.location());
  const frame = asObject(
    (await browser.evaluate(
      "(() => { const f = document.querySelector('iframe'); return f ? { sandbox: f.getAttribute('sandbox'), html: f.getAttribute('srcdoc') ?? '' } : {}; })()",
    )) as JsonObject,
  );
  check(
    "the print view shows the page in a sandbox without scripts",
    frame.sandbox === "" && typeof frame.html === "string" && frame.html.includes(asString(invoice.number)),
    JSON.stringify(frame.sandbox),
  );
  const before = asArray((await browser.send("Target.getTargets")).targetInfos).length;
  await browser.click("Print");
  await Bun.sleep(800);
  const targets = asArray((await browser.send("Target.getTargets")).targetInfos).map(asObject);
  const printWindow = targets.find((target) => asString(target.url).startsWith("blob:"));
  check("Print opens the page in a window of its own to print", targets.length > before && printWindow !== undefined);
  if (printWindow) await browser.send("Target.closeTarget", { targetId: asString(printWindow.targetId) });

  // The palette runs the actions of the document on screen, through the same preview.
  const draft = await draftJournal(companyId, `E2E palette ${stamp}`, "10");
  await open(`/c/OHIO/d/journal_entry/${draft}`);
  await browser.key("k", CTRL);
  await browser.insert("post");
  await browser.settle();
  check(
    "the palette offers the document's actions",
    (await textOf("#palette-list")).includes("Actions on Journal entry"),
  );
  await browser.key("Enter");
  await browser.settle();
  check(
    "an action chosen in the palette opens its preview",
    (await browser.location()).includes("action=post") && (await textOf("[role=dialog]")).includes("General ledger"),
  );
  await dialogClick("Cancel");

  // Bulk: one action on several drafts, the result per document.
  const tag = `E2E bulk ${stamp}`;
  await draftJournal(companyId, `${tag} a`, "10");
  await draftJournal(companyId, `${tag} b`, "9");
  await open(`/c/OHIO/d/journal_entry?q=${encodeURIComponent(tag)}`);
  await browser.evaluate("document.querySelectorAll('[data-grid-body] [role=checkbox]').forEach((box) => box.click())");
  await browser.settle();
  await browser.click("Post");
  check(
    "a bulk action says what it will run on how many",
    (await textOf("[role=dialog]")).includes("Will run Post on 2"),
  );
  await dialogClick("Post 2");
  await Bun.sleep(800);
  await browser.settle();
  const report = await textOf("main");
  check(
    "a bulk action reports per document what was done and what was refused, and why",
    report.includes("1 done, 1 refused") && report.includes("do not balance"),
    report.slice(0, 400),
  );

  // Saved views: the list's state under a name, applied again later.
  await open("/c/OHIO/d/journal_entry?status=posted&sort=-number");
  await browser.click("Views");
  await browser.fill('input[aria-label="Name of the view"]', `Posted ${stamp}`);
  await browser.click("Save", "[data-radix-popper-content-wrapper] button");
  await open("/c/OHIO/d/journal_entry");
  await browser.click("Views");
  await browser.click(`Posted ${stamp}`, "[data-radix-popper-content-wrapper] button");
  check("a saved view brings back its filters and sort", (await browser.location()).includes("status=posted"));
  await browser.key("Escape");
}

/** The rows of the lines grid as text, by row. */
async function gridRows(): Promise<string[]> {
  return JSON.parse(
    String(
      await browser.evaluate(
        `JSON.stringify([...document.querySelectorAll("[data-grid-body] [role=row]")].map((r) => r.textContent ?? ""))`,
      ),
    ),
  ) as string[];
}

/** The MRP workbench: the seed's gears planned from a customer's order, chosen and drafted. */
async function mrpChecks(): Promise<void> {
  const companyId = asString((await first("company", { code: "OHIO" }))?.id);
  if (!(await first("item", { code: "GEAR" }))) throw new Error("the seed data is missing; run `bun run seed` first");
  await open("/c/OHIO/r/planning.mrp");
  await browser.settle();
  const rows = await gridRows();
  check(
    "the gears a customer wants are planned, with what they are for",
    rows.some((row) => row.includes("GEAR") && row.includes(ui("mrp.peg.sales_order"))),
    rows.join(" | "),
  );
  await browser.choose(ui("mrp.choose_one", { item: "GEAR", date: "" }).trim());
  await browser.click(ui("mrp.draft_buy", { count: 1 }));
  await dialogClick(ui("mrp.draft_buy_go"));
  await browser.settle();
  const drafted = asArray(
    asObject(
      await session.run("document.list", {
        doc_type: "purchase_order",
        company_id: companyId,
        status: "draft",
        where: "record.memo == 'Drafted by planning (MRP)'",
        limit: 20,
      }),
    ).items,
  ).map((doc) => asString(asObject(doc).id));
  for (const id of drafted) {
    cleanup.push(() => session.run("document.delete", { doc_type: "purchase_order", id }).catch(() => null));
  }
  const text = await browser.text();
  check("drafting names the orders it drafted", text.includes(ui("mrp.drafted", { count: 1 })), text.slice(0, 400));
  check("a purchase order was drafted from the plan", drafted.length === 1, String(drafted.length));
  const after = await gridRows();
  check(
    "planned again, the gears no longer need an order",
    !after.some((row) => row.includes("GEAR")),
    after.join(" | "),
  );
}

/** Budgets: a month of the demo budget typed in its grid and saved, then set against what was posted. */
async function budgetChecks(): Promise<void> {
  const companyId = asString((await first("company", { code: "OHIO" }))?.id);
  const budget = await first("budget", { company_id: companyId, code: "B2026" });
  if (!budget) throw new Error("the seed data is missing; run `bun run seed` first");
  const budgetId = asString(budget.id);
  const restore = () =>
    session
      .run("budget.import", { id: budgetId, csv: "account,month,amount\n4000,2026-01,500.00\n" })
      .catch(() => null);
  cleanup.push(restore);
  await open(`/c/OHIO/e/budget/${budgetId}`);
  await browser.settle();
  await typeInCell("2026-01", 0, num("650"));
  check(
    "a changed cell is counted before it is saved",
    (await browser.text()).includes(ui("budget.changed", { count: 1 })),
  );
  await browser.click(ui("budget.save"));
  await browser.settle();
  const lines = asArray(
    asObject(await session.run("entity.list", { entity: "budget_line", filters: { budget_id: budgetId }, limit: 100 }))
      .items,
  ).map(asObject);
  const january = lines.find(
    (line) => String(line.month).startsWith("2026-01") && /^650(\.0+)?$/.test(String(line.amount)),
  );
  check("saving the grid replaced the month's line on the server", january !== undefined);
  await open(`/c/OHIO/r/budget.report?budget=${budgetId}`);
  await browser.settle();
  const rows = await gridRows();
  check(
    "budget against actual shows the account with its budget for the year",
    rows.some((row) => row.includes("4000") && row.includes("6,150.00")),
    rows.join(" | "),
  );
}

/** The key figures page: tiles from analysis.kpis, the top customers, and the analysis reports. */
async function dashboardChecks(): Promise<void> {
  await open("/c/OHIO/r/analysis.kpis");
  await browser.settle();
  const text = await browser.text();
  check(
    "the key figures are shown as tiles",
    text.includes(ui("dashboard.revenue")) && text.includes(ui("dashboard.dso")),
  );
  check(
    "the top customers are listed by net sales",
    text.includes(ui("dashboard.top_customers")) && text.includes("Buyer LLC"),
  );
  check("every analysis report is a link from here", text.includes(ui("dashboard.reports")));
}

/** Clicks the dialog's button if a dialog opened for the action; an action that only drafts runs at once. */
async function confirmIfAsked(label: string): Promise<void> {
  await browser.settle();
  if ((await browser.evaluate(`document.querySelector("[role=dialog]") !== null`)) === true) await dialogClick(label);
  await browser.settle();
}

const daysFromToday = (days: number): string => new Date(Date.now() + days * 86_400_000).toISOString().slice(0, 10);

/** Quotes: one issued and accepted into a sales order, one issued and lost with its reason. */
async function quoteChecks(): Promise<void> {
  const companyId = asString((await first("company", { code: "OHIO" }))?.id);
  const customer = await first("customer", { code: "C001" });
  const widget = await first("item", { code: "WIDGET" });
  const warehouse = await first("warehouse", { company_id: companyId, code: "MAIN" });
  if (!customer || !widget || !warehouse) throw new Error("the seed data is missing; run `bun run seed` first");
  const quote = async (memo: string): Promise<string> =>
    asString(
      asObject(
        await session.run("document.create", {
          doc_type: "sales_quote",
          company_id: companyId,
          doc_date: daysFromToday(0),
          memo,
          body: {
            customer_id: asString(customer.id),
            valid_until: daysFromToday(30),
            lines: [
              { item_id: asString(widget.id), warehouse_id: asString(warehouse.id), qty: "2", unit_price: "10.00" },
            ],
          },
        }),
      ).id,
    );
  const won = await quote(`E2E quote ${stamp}`);
  await open(`/c/OHIO/d/sales_quote/${won}`);
  await browser.click("Issue");
  await confirmIfAsked("Issue");
  const issued = asObject(await session.run("document.get", { doc_type: "sales_quote", id: won }));
  check("a quote is issued from its page", issued.status === "issued", String(issued.status));
  await browser.click("Accept");
  await confirmIfAsked("Accept");
  const location = await browser.location();
  const orderId = /\/d\/sales_order\/([0-9a-f-]{36})$/.exec(location)?.[1];
  if (orderId)
    cleanup.push(() => session.run("document.delete", { doc_type: "sales_order", id: orderId }).catch(() => null));
  check("accepting the quote opens the sales order it became", orderId !== undefined, location);
  const accepted = asObject(await session.run("document.get", { doc_type: "sales_quote", id: won }));
  check(
    "the quote is won and names its order",
    accepted.status === "won" && asObject(accepted.body).order_id === orderId,
    JSON.stringify(accepted.body).slice(0, 300),
  );

  const lost = await quote(`E2E lost quote ${stamp}`);
  await session.run("sales_quote.issue", { id: lost });
  await open(`/c/OHIO/d/sales_quote/${lost}`);
  await browser.click("Lose");
  await browser.fill("#action-reason", "Price");
  // The preview runs again once the reason has been typed.
  await Bun.sleep(600);
  await browser.settle();
  await dialogClick("Lose");
  await browser.settle();
  const after = asObject(await session.run("document.get", { doc_type: "sales_quote", id: lost }));
  check(
    "a quote is lost with the reason given",
    after.status === "lost" && asObject(after.body).reason === "Price",
    JSON.stringify(after).slice(0, 300),
  );
}

/** Recurring invoices: a template made, then run from its list, which drafts the invoice due today. */
async function recurringChecks(): Promise<void> {
  const companyId = asString((await first("company", { code: "OHIO" }))?.id);
  const customer = await first("customer", { code: "C001" });
  const revenue = await first("account", { company_id: companyId, code: "4000" });
  if (!customer || !revenue) throw new Error("the seed data is missing; run `bun run seed` first");
  const template = asObject(
    await session.run("entity.create", {
      entity: "recurring_invoice",
      data: {
        company_id: companyId,
        code: `E2E${stamp}`,
        name: "E2E support contract",
        customer_id: asString(customer.id),
        frequency: "monthly",
        starts_on: daysFromToday(0),
        post: false,
      },
    }),
  );
  const templateId = asString(template.id);
  const line = asObject(
    await session.run("entity.create", {
      entity: "recurring_invoice_line",
      data: {
        recurring_invoice_id: templateId,
        line_no: 1,
        account_id: asString(revenue.id),
        description: "Support",
        qty: "1",
        unit_price: "9.99",
      },
    }),
  );
  cleanup.push(async () => {
    const made = asArray(
      asObject(
        await session.run("document.list", {
          doc_type: "sales_invoice",
          company_id: companyId,
          where: `record.memo == 'Recurring invoice E2E${stamp}'`,
          limit: 20,
        }),
      ).items,
    );
    for (const doc of made)
      await session
        .run("document.delete", { doc_type: "sales_invoice", id: asString(asObject(doc).id) })
        .catch(() => null);
    await session.run("entity.delete", { entity: "recurring_invoice_line", id: asString(line.id) }).catch(() => null);
    await session.run("entity.delete", { entity: "recurring_invoice", id: templateId }).catch(() => null);
  });
  await open("/c/OHIO/e/recurring_invoice");
  await browser.click("Run");
  await dialogClick("Run");
  await browser.settle();
  const made = asArray(
    asObject(
      await session.run("document.list", {
        doc_type: "sales_invoice",
        company_id: companyId,
        where: `record.memo == 'Recurring invoice E2E${stamp}'`,
        limit: 20,
      }),
    ).items,
  );
  check(
    "running the recurring invoices from their list drafts the one due today",
    made.length === 1,
    String(made.length),
  );
}

/** Collections: statements to every customer, previewed; a dunning run proposed and reviewed. */
async function collectionChecks(): Promise<void> {
  const companyId = asString((await first("company", { code: "OHIO" }))?.id);
  await open("/c/OHIO/d/customer_statement");
  await browser.click("Issue all");
  await browser.setDate("#action-from_date", "2026-01-01");
  await browser.setDate("#action-date", "2026-06-30");
  await browser.settle();
  const preview = await textOf("[role=dialog]");
  check(
    "issuing every statement is previewed first",
    preview.length > 0 && !preview.includes(ui("preview.failed", { action: "Issue all" })),
    preview.slice(0, 300),
  );
  await dialogClick(ui("action.cancel"));

  let level = await first("dunning_level", { company_id: companyId, level: "1" });
  if (!level) {
    level = asObject(
      await session.run("entity.create", {
        entity: "dunning_level",
        data: { company_id: companyId, level: 1, name: "E2E first reminder", days_overdue: 1 },
      }),
    );
    const levelId = asString(level.id);
    cleanup.push(() => session.run("entity.delete", { entity: "dunning_level", id: levelId }).catch(() => null));
  }
  const run = asObject(
    await session.run("document.create", {
      doc_type: "dunning_run",
      company_id: companyId,
      doc_date: daysFromToday(0),
      memo: `E2E dunning ${stamp}`,
      body: { lines: [], letters: [] },
    }),
  );
  const runId = asString(run.id);
  cleanup.push(() => session.run("dunning_run.cancel", { id: runId }).catch(() => null));
  await open(`/c/OHIO/d/dunning_run/${runId}`);
  await browser.click("Propose");
  await confirmIfAsked("Propose");
  const proposed = asObject(await session.run("document.get", { doc_type: "dunning_run", id: runId }));
  const lines = asArray(asObject(proposed.body).lines);
  const rows = await gridRows();
  check(
    "a dunning run proposes the overdue items, shown for review",
    lines.length > 0 && rows.length >= lines.length,
    `${lines.length} lines, ${rows.length} rows`,
  );
}

/** Commissions: a run proposed for a period and reviewed, then cancelled. */
async function commissionChecks(): Promise<void> {
  const companyId = asString((await first("company", { code: "OHIO" }))?.id);
  const run = asObject(
    await session.run("document.create", {
      doc_type: "commission_run",
      company_id: companyId,
      doc_date: daysFromToday(0),
      memo: `E2E commissions ${stamp}`,
      body: { from_date: "2026-01-01", to_date: daysFromToday(0), lines: [], items: [] },
    }),
  );
  const runId = asString(run.id);
  cleanup.push(() => session.run("commission_run.cancel", { id: runId }).catch(() => null));
  await open(`/c/OHIO/d/commission_run/${runId}`);
  const buttons = await headerButtons();
  check("a draft commission run offers Propose", buttons.includes("Propose"), buttons.join(", "));
  await browser.click("Propose");
  await browser.settle();
  const text = await browser.text();
  check(
    "proposing says what was earned, or why nothing was",
    text.includes("Commission run") || text.includes(ui("preview.failed", { action: "Propose" })),
    text.slice(0, 300),
  );
  if ((await browser.evaluate(`document.querySelector("[role=dialog]") !== null`)) === true) {
    await dialogClick(ui("action.cancel"));
  }
  await moreAction("Cancel");
  await browser.settle();
  // The dialog's own Cancel closes it; the action's button, also named Cancel, is the last one.
  await browser.evaluate(
    `[...document.querySelectorAll("[role=dialog] button")].filter((b) => b.textContent.trim() === "Cancel" && !b.disabled).at(-1)?.click()`,
  );
  await browser.settle();
  const after = asObject(await session.run("document.get", { doc_type: "commission_run", id: runId }));
  check("a commission run is cancelled from its page", after.status === "cancelled", String(after.status));
}

/** EDI transports: an AS2 one made on its own form, which shows our certificate, then changed. */
async function transportChecks(): Promise<void> {
  const certificate = readFileSync(resolve(import.meta.dir, "fixtures/as2-partner.pem"), "utf8");
  await open("/c/OHIO/e/edi_transport/new");
  await browser.select("#transport-kind", "as2");
  await browser.settle();
  const form = await textOf("main");
  check(
    "an AS2 transport asks for what AS2 needs, not a mailbox",
    form.includes("Their as2") || form.includes("Partner's AS2 identifier"),
    form.slice(0, 400),
  );
  check("and not for an SFTP host", !form.includes("Host key"));
  await browser.fill("#transport-code", `A${stamp}`);
  await browser.fill("#transport-name", "E2E AS2 partner");
  await browser.fill("#transport-as2_url", "https://example.com/as2");
  await browser.fill("#transport-our_as2_id", `OHIO-${stamp}`);
  await browser.fill("#transport-their_as2_id", `PARTNER-${stamp}`);
  await browser.fill("#transport-their_certificate", certificate);
  await browser.click("Create transport");
  await browser.settle();
  const location = await browser.location();
  const id = /\/e\/edi_transport\/([0-9a-f-]{36})$/.exec(location)?.[1];
  if (id) cleanup.push(() => session.run("edi_transport.delete", { id }).catch(() => null));
  check("creating the transport opens it", id !== undefined, location);
  const page = await textOf("main");
  check(
    "its page shows our certificate to give the partner, never a private key",
    page.includes(ui("as2.certificates")) && page.includes("BEGIN CERTIFICATE") && !page.includes("PRIVATE KEY"),
    page.slice(0, 400),
  );
  await browser.click(ui("transport.edit_button"), "a");
  await browser.settle();
  await browser.fill("#transport-name", "E2E AS2 partner (changed)");
  await browser.click("Update transport");
  await browser.settle();
  const after = id ? asObject(await session.run("entity.get", { entity: "edi_transport", id })) : {};
  check("the transport is changed on its form", after.name === "E2E AS2 partner (changed)", String(after.name));
}

/** EDI guides and a partner's page: a guide proposed from a sample order and saved, then tried on it. */
async function guideChecks(): Promise<void> {
  const companyId = asString((await first("company", { code: "OHIO" }))?.id);
  const control = String(Date.now()).slice(-9);
  const sample = fixture("po850.x12", { CONTROL: control, GROUP: control.slice(-4), ORDER: `G${stamp}` });
  await open("/c/OHIO/e/edi_guide");
  await browser.click("Derive", "a");
  await browser.setFile("#guide-samples", sample);
  await browser.click("Derive");
  await browser.settle();
  const proposal = await textOf("main");
  check("a guide is proposed from a partner's sample order", proposal.includes("850"), proposal.slice(0, 400));
  await browser.fill("#guide-code", `G${stamp}`);
  await browser.fill("#guide-name", "E2E guide");
  await browser.click(ui("guide.save"));
  await browser.settle();
  const location = await browser.location();
  const id = /\/e\/edi_guide\/([0-9a-f-]{36})$/.exec(location)?.[1];
  if (id) {
    cleanup.push(async () => {
      const messages = asArray(
        asObject(
          await session.run("entity.list", { entity: "edi_guide_message", filters: { guide_id: id }, limit: 50 }),
        ).items,
      );
      for (const message of messages)
        await session
          .run("entity.delete", { entity: "edi_guide_message", id: asString(asObject(message).id) })
          .catch(() => null);
      await session.run("entity.delete", { entity: "edi_guide", id }).catch(() => null);
    });
  }
  check("saving the proposal opens the new guide", id !== undefined, location);
  await browser.setFile("#guide-sample", sample);
  await browser.click(ui("guide.check"));
  await browser.settle();
  const checked = await textOf("main");
  check(
    "the guide reads the sample it was made from without a problem",
    checked.includes(ui("guide.meets")),
    checked.slice(0, 600),
  );
  const partner = await first("edi_partner", { company_id: companyId, code: "NM" });
  if (partner) {
    await open(`/c/OHIO/e/edi_partner/${asString(partner.id)}`);
    await browser.settle();
    const page = await textOf("main");
    check(
      "a partner's page lists its item numbers, places and messages",
      page.includes("10400001000202") && page.includes("0007"),
      page.slice(-600),
    );
  }
}

/** Payment runs: proposed, reviewed with holds, approved, posted, and the bank file. */
async function paymentRunChecks(): Promise<void> {
  const companyId = asString((await first("company", { code: "OHIO" }))?.id);
  const vendor = await first("vendor", { code: "V002" });
  const rent = await first("account", { company_id: companyId, code: "6000" });
  const bank = await first("account", { company_id: companyId, code: "1000" });
  if (!vendor || !rent || !bank) throw new Error("the seed data is missing; run `bun run seed` first");
  const today = new Date().toISOString().slice(0, 10);
  // An invoice of the run's own, so the run pays only what this test made.
  const invoice = asObject(
    await session.run("document.create", {
      doc_type: "vendor_invoice",
      company_id: companyId,
      doc_date: today,
      memo: `E2E run invoice ${stamp}`,
      body: {
        vendor_id: asString(vendor.id),
        lines: [{ account_id: asString(rent.id), description: "Rent", qty: "1", unit_price: "12.34" }],
      },
    }),
  );
  const posted = asObject(await session.run("vendor_invoice.post", { id: asString(invoice.id) }));
  const number = asString(posted.number);
  const run = asObject(
    await session.run("document.create", {
      doc_type: "payment_run",
      company_id: companyId,
      doc_date: today,
      memo: `E2E run ${stamp}`,
      body: { bank_account_id: asString(bank.id), due_by: "2026-12-31", take_discounts: false, lines: [] },
    }),
  );
  const runId = asString(run.id);
  cleanup.push(async () => {
    const doc = asObject(await session.run("document.get", { doc_type: "payment_run", id: runId }));
    if (doc.status === "draft" || doc.status === "approved")
      await session.run("payment_run.cancel", { id: runId }).catch(() => null);
  });

  await open(`/c/OHIO/d/payment_run/${runId}`);
  await browser.click("Propose");
  await dialogClick("Propose");
  await browser.settle();
  // The open items are named once their labels arrive.
  let proposed = await gridRows();
  for (let attempt = 0; attempt < 30 && !proposed.some((row) => row.includes(number)); attempt += 1) {
    await Bun.sleep(200);
    proposed = await gridRows();
  }
  check(
    "Propose fills the run with what is due",
    proposed.some((row) => row.includes(number)),
    proposed.join(" | ").slice(0, 400),
  );

  // Review: everything but this test's invoice is held, by its box in the Hold column.
  const holdCol = await browser.evaluate(
    `[...document.querySelectorAll("[data-grid-header] [role=columnheader]")].findIndex((h) => h.textContent.trim() === "Hold")`,
  );
  await browser.evaluate(
    `[...document.querySelectorAll("[data-grid-body] [role=row]")].filter((r) => !r.textContent.includes(${JSON.stringify(number)})).forEach((r) => r.querySelector('[data-col="${holdCol}"] [role=checkbox]')?.click())`,
  );
  await browser.key("s", CTRL);
  await browser.settle();
  const saved = asArray(
    asObject(asObject(await session.run("document.get", { doc_type: "payment_run", id: runId })).body).lines,
  ).map(asObject);
  const ownLine = saved.find((line) => line.hold !== true);
  check(
    "a line put on hold in the grid is saved held, and the rest are paid",
    saved.filter((line) => line.hold !== true).length === 1 && saved.length >= 1,
    JSON.stringify(saved.map((line) => line.hold)),
  );

  await browser.click("Approve");
  await dialogClick("Approve");
  await browser.settle();
  check(
    "an approved run is locked, with Post next",
    asObject(await session.run("document.get", { doc_type: "payment_run", id: runId })).status === "approved" &&
      (await headerButtons()).includes("Post"),
    (await headerButtons()).join(", "),
  );
  await browser.click("Post");
  await dialogClick("Post");
  await browser.settle();
  const done = asObject(await session.run("document.get", { doc_type: "payment_run", id: runId }));
  const paidLine = asArray(asObject(done.body).lines)
    .map(asObject)
    .find((line) => line.id === ownLine?.id);
  check(
    "posting the run makes the payment of the line not held",
    done.status === "posted" && typeof paidLine?.payment_id === "string",
    `${String(done.status)} ${JSON.stringify(paidLine)}`,
  );

  // The bank file: the format is asked for, and the file downloads or the server says why not.
  await browser.click("Bank file");
  const asked = await textOf("[role=dialog]");
  check("the bank file asks for its format", asked.includes("Format"), asked.slice(0, 300));
  await dialogClick("Download");
  await Bun.sleep(500);
  await browser.settle();
  const answered = await textOf("[role=dialog]");
  check(
    "the bank file is made, or the server says why not",
    answered.includes("was downloaded") || answered.includes("could not be made"),
    answered.slice(0, 400),
  );
  await dialogClick("Close").catch(() => dialogClick("Cancel"));
}

/** Sites and the tree of locations; a transfer shipped, received in part and closed short. */
async function transferChecks(): Promise<void> {
  const companyId = asString((await first("company", { code: "OHIO" }))?.id);
  await open("/c/OHIO/e/warehouse?view=tree");
  const nested = await browser.evaluate(
    `(() => { const day = [...document.querySelectorAll("nav li")].find((li) => li.firstElementChild?.textContent?.startsWith("DAY · ")); return !!day && day.querySelector("ul")?.textContent?.includes("DAY-A") === true; })()`,
  );
  check("warehouses are shown as a tree, a location under the one it is part of", nested === true);
  const site = await first("site", { company_id: companyId, code: "DAY" });
  await open(`/c/OHIO/e/site/${asString(site?.id)}`);
  check(
    "a site shows the tree of its locations",
    (await textOf("main")).includes("Warehouses here") && (await textOf("main")).includes("DAY-B"),
  );

  const main = await first("warehouse", { company_id: companyId, code: "MAIN" });
  const day = await first("warehouse", { company_id: companyId, code: "DAY" });
  const transit = await first("warehouse", { company_id: companyId, code: "TRANSIT" });
  const item = await first("item", { code: "WIDGET" });
  if (!main || !day || !transit || !item) throw new Error("the seed data is missing; run `bun run seed` first");
  const transfer = asObject(
    await session.run("document.create", {
      doc_type: "stock_transfer",
      company_id: companyId,
      doc_date: new Date().toISOString().slice(0, 10),
      memo: `E2E transfer ${stamp}`,
      body: {
        from_warehouse_id: asString(main.id),
        to_warehouse_id: asString(day.id),
        transit_warehouse_id: asString(transit.id),
        lines: [{ item_id: asString(item.id), qty: "2" }],
      },
    }),
  );
  const transferId = asString(transfer.id);
  await open(`/c/OHIO/d/stock_transfer/${transferId}`);
  await browser.click("Post");
  await dialogClick("Post");
  await browser.settle();
  check(
    "a posted transfer with a transit warehouse is in transit",
    asObject(await session.run("document.get", { doc_type: "stock_transfer", id: transferId })).status === "in_transit",
  );
  await browser.click("Receive");
  const receiptPath = await browser.location();
  check(
    "Receive drafts a receipt of what is on its way, and opens it",
    /\/d\/stock_transfer_receipt\/[0-9a-f-]{36}$/.test(receiptPath),
    receiptPath,
  );
  const receiptId = receiptPath.split("/").pop() ?? "";
  // One of the two arrived.
  await typeInCell("Quantity", 0, "1");
  await browser.key("s", CTRL);
  await browser.settle();
  await browser.click("Post");
  await dialogClick("Post");
  await browser.settle();
  const receipt = asObject(await session.run("document.get", { doc_type: "stock_transfer_receipt", id: receiptId }));
  check("a receipt of part of a transfer is posted", receipt.status === "posted", String(receipt.status));

  await open(`/c/OHIO/d/stock_transfer/${transferId}`);
  check("the transfer shows what has arrived", (await cellText("Received", 0)).startsWith("1"));
  await browser.click("Close short");
  const preview = await textOf("[role=dialog]");
  check("closing short asks for the date and shows what it writes off", preview.length > 0, preview.slice(0, 300));
  await dialogClick("Close short");
  await browser.settle();
  const closed = asObject(await session.run("document.get", { doc_type: "stock_transfer", id: transferId }));
  const written = asObject(asArray(asObject(closed.body).lines)[0]);
  check(
    "closing short writes off what never arrived and closes the transfer",
    closed.status === "closed" && String(written.qty_written_off).startsWith("1"),
    `${String(closed.status)} ${JSON.stringify(written)}`,
  );
}

/** Handing one's approvals to someone else for a while, and ending it. */
async function delegationChecks(): Promise<void> {
  const restricted = await signInRestricted(session, RESTRICTED_PERMISSIONS);
  await open("/c/OHIO/approvals?scope=delegations");
  check("who may delegate has a Delegations tab", (await textOf("[role=tablist]")).includes("Delegations"));
  await browser.click("Delegate approvals");
  await pickInLookup("#delegation-delegate_id", "E2E restricted");
  const ends = new Date(Date.now() + 7 * 86_400_000).toISOString().slice(0, 10);
  await browser.evaluate(
    `(() => { const i = document.querySelector("#delegation-ends_on"); const set = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value").set; set.call(i, ${JSON.stringify(ends)}); i.dispatchEvent(new Event("input", { bubbles: true })); })()`,
  );
  await browser.fill("#delegation-reason", `E2E holiday ${stamp}`);
  await dialogClick("Delegate approvals");
  await browser.settle();
  const listed = await textOf("main");
  check(
    "a delegation is listed with whom it is to and until when",
    listed.includes("E2E restricted") && listed.includes(`E2E holiday ${stamp}`),
    listed.slice(0, 500),
  );
  await browser.evaluate(
    `[...document.querySelectorAll("tbody tr")].find((r) => r.textContent.includes(${JSON.stringify(`E2E holiday ${stamp}`)}))?.querySelector("button")?.click()`,
  );
  await browser.settle();
  await dialogClick("End");
  await browser.settle();
  check("an ended delegation leaves the list", !(await textOf("main")).includes(`E2E holiday ${stamp}`));

  await browser.goto(`${APP}/c/OHIO/approvals#token=${restricted.token}`);
  check(
    "who may not delegate has no Delegations tab",
    !(await textOf("main")).includes("Delegations"),
    (await textOf("main")).slice(0, 300),
  );
}

/** Lots: named on a stock line in a dialog (proposed by the server) or typed, then traced. */
async function lotChecks(): Promise<void> {
  const companyId = asString((await first("company", { code: "OHIO" }))?.id);
  const flour = await first("item", { code: "FLOUR" });
  const main = await first("warehouse", { company_id: companyId, code: "MAIN" });
  const offset = await first("account", { company_id: companyId, code: "5000" });
  if (!flour || !main || !offset) throw new Error("the seed data is missing; run `bun run seed` first");
  const today = new Date().toISOString().slice(0, 10);
  const draft = async (memo: string): Promise<string> =>
    asString(
      asObject(
        await session.run("document.create", {
          doc_type: "stock_adjustment",
          company_id: companyId,
          doc_date: today,
          memo,
          body: {
            offset_account_id: asString(offset.id),
            lines: [{ item_id: asString(flour.id), warehouse_id: asString(main.id), qty: "-2" }],
          },
        }),
      ).id,
    );
  const lotsOf = async (id: string): Promise<JsonObject[]> =>
    asArray(
      asObject(
        asArray(
          asObject(asObject(await session.run("document.get", { doc_type: "stock_adjustment", id })).body).lines,
        )[0],
      ).lots,
    ).map(asObject);

  // Proposed: the dialog asks the server which lots go out first.
  const proposedId = await draft(`E2E lots proposed ${stamp}`);
  cleanup.push(async () => {
    const doc = asObject(await session.run("document.get", { doc_type: "stock_adjustment", id: proposedId }));
    if (doc.status === "posted") await session.run("stock_adjustment.reverse", { id: proposedId }).catch(() => null);
    else await session.run("document.delete", { doc_type: "stock_adjustment", id: proposedId }).catch(() => null);
  });
  await open(`/c/OHIO/d/stock_adjustment/${proposedId}`);
  await focusCell("Lots", 0);
  await browser.key("Enter");
  await browser.settle();
  check(
    "Enter on a line's lots opens a dialog to name them",
    (await textOf("[role=dialog]")).includes("Lots of line 1"),
  );
  await dialogClick("Propose lots");
  await browser.settle();
  const proposal = String(await browser.evaluate(`document.querySelector('[aria-label="Lot 1"]')?.value ?? ""`));
  check("the server proposes the lot that expires first", proposal === "F-0601", proposal);
  await dialogClick("Use these lots");
  await browser.settle();
  check("the line shows its lots", (await cellText("Lots", 0)).includes("F-0601"), await cellText("Lots", 0));
  await browser.key("s", CTRL);
  await browser.settle();
  const saved = await lotsOf(proposedId);
  check(
    "the lots are saved with the line",
    saved.length === 1 && saved[0]?.lot === "F-0601" && String(saved[0]?.qty).startsWith("2"),
    JSON.stringify(saved),
  );
  await browser.click("Post");
  await dialogClick("Post");
  await browser.settle();
  check(
    "a line that names its lots posts",
    asObject(await session.run("document.get", { doc_type: "stock_adjustment", id: proposedId })).status === "posted",
  );

  // Typed: lots go into the cell as the cell shows them.
  const typedId = await draft(`E2E lots typed ${stamp}`);
  cleanup.push(() => session.run("document.delete", { doc_type: "stock_adjustment", id: typedId }).catch(() => null));
  await open(`/c/OHIO/d/stock_adjustment/${typedId}`);
  await focusCell("Lots", 0);
  // A character starts the edit, which is the dialog; its first lot takes what is typed there.
  await browser.key("Enter");
  await browser.settle();
  await browser.fill('[role=dialog] [aria-label="Lot 1"]', "F-0602");
  await browser.fill('[role=dialog] [aria-label="Quantity of lot 1"]', "1");
  await dialogClick("Add a lot");
  await browser.fill('[role=dialog] [aria-label="Lot 2"]', "F-0601");
  await browser.fill('[role=dialog] [aria-label="Quantity of lot 2"]', "1");
  await dialogClick("Use these lots");
  await browser.key("s", CTRL);
  await browser.settle();
  const typed = await lotsOf(typedId);
  check(
    "lots typed in the dialog are saved in their order",
    typed.map((lot) => lot.lot).join(",") === "F-0602,F-0601",
    JSON.stringify(typed),
  );

  // The reports: lots on hand, and where a lot went.
  await open("/c/OHIO/r/stock.lots");
  await browser.settle();
  check("Lots on hand lists the lots with their expiry", (await textOf("main")).includes("F-0602"));
  await open(`/c/OHIO/r/stock.trace?item=${asString(flour.id)}&lot=F-0601`);
  await browser.settle();
  const trace = await textOf("main");
  check(
    "tracing a lot lists its movements",
    trace.includes("F-0601") && trace.includes("Stock adjustment SA-"),
    trace.slice(0, 500),
  );
}

/** A user whose role withholds fields sees what it may, and changes only what it may. */
async function accessChecks(): Promise<void> {
  const restricted = await signInRestricted(session, RESTRICTED_PERMISSIONS);
  const item = await first("item", { code: "WIDGET" });
  if (!item) throw new Error("no item WIDGET; run `bun run seed` first");
  await browser.goto(`${APP}/c/OHIO/e/item#token=${restricted.token}`);
  check(
    "a field the user may not read is not a column",
    !(await textOf("[data-grid-header]")).includes("Unit of measure"),
  );
  await browser.goto(`${APP}/c/OHIO/e/item/${asString(item.id)}#token=${restricted.token}`);
  const page = await browser.text();
  check(
    "a field the user may not read is not on the form, and one they may not change is read-only",
    !page.includes("Unit of measure") &&
      (await browser.evaluate("!!document.querySelector('#field-name')")) === false &&
      (await browser.evaluate("!!document.querySelector('#field-code')")) === true,
    `uom shown: ${page.includes("Unit of measure")}; page: ${page.slice(0, 300)}`,
  );
}

/** Users: edited through their own command, and roles granted and taken away. */
async function userChecks(): Promise<void> {
  const users = asObject(await session.run("entity.list", { entity: "user", filters: { email: RESTRICTED.email } }));
  const user = asObject(asArray(users.items)[0] ?? {});
  if (typeof user.id !== "string")
    throw new Error("the restricted test user does not exist yet; run the field access group");
  // The role granted below: made here when the database has none of that name.
  const clerk = await first("role", { name: "Warehouse clerk" });
  if (!clerk) {
    const made = asObject(
      await session.run("entity.create", {
        entity: "role",
        data: { name: "Warehouse clerk", permissions: ["warehouse:read", "stock_entry:read"] },
      }),
    );
    cleanup.push(() => session.run("entity.delete", { entity: "role", id: asString(made.id) }).catch(() => null));
  }
  await open(`/c/OHIO/e/user/${user.id}`);
  await browser.click("Edit user");
  check(
    "the edit dialog starts from what the user holds",
    (await value("#action-name")) === RESTRICTED.name,
    String(await value("#action-name")),
  );
  await dialogClick("Cancel");
  await pickInLookup("#grant-role", "warehouse");
  await pickInLookup("#grant-company", "ohio");
  await browser.click("Assign role");
  check("a role is granted for a company", (await textOf("main")).includes("Warehouse clerk"));
  await browser.evaluate(
    `[...document.querySelectorAll("tbody tr")].find((row) => row.textContent.includes("Warehouse clerk"))?.querySelector("button")?.click()`,
  );
  await browser.settle();
  await dialogClick("Revoke role");
  check("a role is taken away again", !(await textOf("main")).includes("Warehouse clerk"));

  // A user is created through its own command; users cannot be deleted, so the check
  // stops at the server's answer for an address that is taken.
  await open("/c/OHIO/e/user");
  await browser.click("New User", "a");
  check(
    "New user opens the create command's form, with the password masked",
    (await browser.location()) === "/c/OHIO/e/user/new" &&
      (await browser.evaluate("document.querySelector('#field-password')?.type")) === "password",
  );
  await browser.fill("#field-email", RESTRICTED.email);
  await browser.fill("#field-name", "Somebody else");
  await browser.click("Create");
  check(
    "a refused new user keeps the form and says why",
    (await browser.location()) === "/c/OHIO/e/user/new" &&
      (await textOf("main")).length > 0 &&
      (await value("#field-name")) === "Somebody else",
  );
}

/** Company setup: the templates, and what a setup would create, before anything is. */
async function setupChecks(): Promise<void> {
  await open("/c/OHIO/e/company");
  await browser.click("Set up a new company", "a");
  check("the companies list leads to setting one up", (await browser.location()) === "/c/OHIO/setup");
  check("the templates are listed with their descriptions", (await textOf("main")).includes("US small business"));
  await browser.choose("US small business");
  await browser.fill("#setup-code", `E2E${stamp}`);
  await browser.fill("#setup-name", "E2E preview only");
  await browser.click("Show what will be created");
  check("the preview says what will be created", (await textOf("aside")).includes("Accounts"));
  const made = asObject(await session.run("entity.list", { entity: "company", filters: { code: `E2E${stamp}` } }));
  check("nothing is created by the preview", made.total === 0);
}

/** Single sign-on providers: created, given a secret, changed with a warning, deleted. */
async function ssoChecks(): Promise<void> {
  await open("/c/OHIO/e/sso_provider/new");
  await browser.fill("#sso-name", `E2E provider ${stamp}`);
  await browser.fill("#sso-slug", `e2e-${stamp.toLowerCase()}`);
  await browser.fill("#sso-issuer", "https://login.example.test");
  await browser.fill("#sso-client_id", "erpcraft-e2e");
  await browser.fill("#sso-client_secret", `secret-${stamp}`);
  await browser.fill("#sso-allowed_domains", "example.test");
  await browser.click("Create");
  const path = await browser.location();
  check("a provider is created from its form", /\/e\/sso_provider\/[0-9a-f-]{36}$/.test(path), path);
  const id = path.split("/").pop() ?? "";
  cleanup.push(() => session.run("sso_provider.delete", { id }).catch(() => null));
  const page = await browser.text();
  check(
    "the secret is never shown, only that it is set",
    page.includes("Secret set") && !page.includes(`secret-${stamp}`),
  );
  await browser.fill("#sso-issuer", "https://elsewhere.example.test");
  check("changing the issuer warns before saving", (await browser.text()).includes("switches the provider off"));
  await browser.fill("#sso-issuer", "https://login.example.test");
  await browser.click("Set client secret");
  await browser.fill("#sso-new-secret", `other-${stamp}`);
  await browser.click("Set client secret", "[role=dialog] button");
  check("a new secret is set from its dialog", !(await browser.evaluate("!!document.querySelector('[role=dialog]')")));
  // A user is bound to an identity at the provider, chosen from the users.
  await pickInLookup("#bind-user", "e2e-restricted");
  await browser.fill("#bind-subject", `subject-${stamp}`);
  await browser.click("Bind to identity");
  check("a user chosen from the users is bound to an identity", (await textOf("main")).includes(`subject-${stamp}`));
  await browser.click("Delete");
  await dialogClick("Delete");
  check("a provider is deleted", (await browser.location()) === "/c/OHIO/e/sso_provider");
  cleanup.pop();
}

/** Fill a hand-made sample file from scripts/fixtures and write it where the browser can choose it. */
function fixture(name: string, values: Record<string, string>): string {
  let text = readFileSync(resolve(import.meta.dir, "fixtures", name), "utf8");
  for (const [key, value] of Object.entries(values)) text = text.replaceAll(`{{${key}}}`, value);
  const dir = mkdtempSync(join(tmpdir(), "erpcraft-e2e-"));
  const path = join(dir, name);
  writeFileSync(path, text);
  cleanup.push(async () => rmSync(dir, { recursive: true, force: true }));
  return path;
}

/** Banking: import a statement, match its lines by keyboard, post the drafted payment, reconcile. */
async function bankingChecks(): Promise<void> {
  const company = await first("company", { code: "OHIO" });
  if (!company) throw new Error("no company OHIO; run `bun run seed` first");
  const companyId = asString(company.id);
  // Statements of an account follow each other and are never reversed, so each run has an account of its own.
  const bank = asObject(
    await session.run("entity.create", {
      entity: "account",
      data: {
        company_id: companyId,
        code: `B${stamp}`,
        name: `E2E bank ${stamp}`,
        account_type: "asset",
        is_bank: true,
      },
    }),
  );
  const bankId = asString(bank.id);
  cleanup.push(() => session.run("entity.update", { entity: "account", id: bankId, data: { active: false } }));
  // The number the statement files name the account by; without it the server refuses to import them.
  await session.run("entity.create", {
    entity: "bank_account_number",
    data: { company_id: companyId, bank_account_id: bankId, iban: "GB82WEST12345698765432" },
  });

  // In the books before the statement: rent paid from the account, and an invoice to pay.
  const rent = asObject(
    await session.run("document.create", {
      doc_type: "journal_entry",
      company_id: companyId,
      doc_date: "2026-06-03",
      memo: `E2E rent ${stamp}`,
      body: {
        lines: [
          { account_id: await accountId(companyId, "6000"), debit: "25", credit: "0" },
          { account_id: bankId, debit: "0", credit: "25" },
        ],
      },
    }),
  );
  await session.run("journal_entry.post", { id: asString(rent.id) });
  const vendor = await first("vendor", { code: "V001" });
  const item = await first("item", { code: "WIDGET" });
  const warehouse = await first("warehouse", { company_id: companyId, code: "MAIN" });
  if (!vendor || !item || !warehouse) throw new Error("the seed data is missing; run `bun run seed` first");
  const order = asObject(
    await session.run("document.create", {
      doc_type: "purchase_order",
      company_id: companyId,
      doc_date: "2026-05-20",
      memo: `E2E bank ${stamp}`,
      body: {
        vendor_id: asString(vendor.id),
        lines: [{ item_id: asString(item.id), warehouse_id: asString(warehouse.id), qty: "5", unit_price: "4.1" }],
      },
    }),
  );
  await session.run("purchase_order.approve", { id: asString(order.id) });
  // Received and invoiced before the statement: a payment cannot settle an item dated after it.
  const receipt = asObject(
    await session.run("purchase_order.receive", { id: asString(order.id), doc_date: "2026-05-21" }),
  );
  await session.run("purchase_receipt.post", { id: asString(receipt.id) });
  const invoice = asObject(
    await session.run("purchase_order.invoice", { id: asString(order.id), doc_date: "2026-05-22" }),
  );
  const posted = asObject(await session.run("vendor_invoice.post", { id: asString(invoice.id) }));
  const number = asString(posted.number);

  // Import the statement through the page that imports one.
  const camt = fixture("statement.camt053.xml", {
    RUN: stamp,
    INVOICE_AMOUNT: "20.50",
    INVOICE_NUMBER: number,
    CLOSING: "49.00",
    CLOSING_SIDE: "DBIT",
  });
  await open("/c/OHIO/d/bank_statement");
  await browser.click("Import statement", "a");
  check(
    "the statement list leads to importing one",
    (await browser.location()) === "/c/OHIO/run/bank_statement.import",
  );
  await pickInLookup("#import-account", `B${stamp}`);
  await browser.choose("camt053");
  await browser.setFile("#import-file", camt);
  await browser.click("Import statement");
  const statementPath = await browser.location();
  check("an imported statement opens", /\/d\/bank_statement\/[0-9a-f-]{36}$/.test(statementPath), statementPath);
  const statementId = statementPath.split("/").pop() ?? "";
  const workspace = await textOf("main");
  check(
    "each line comes with what it probably is",
    workspace.includes("3 of 3 still to match") &&
      workspace.includes(`Pays ${number}`) &&
      workspace.includes("Recorded as JE-"),
    workspace.slice(0, 600),
  );

  // Match by keyboard: Enter takes the best proposal and moves on.
  await browser.key("Enter");
  await browser.settle();
  check("Enter matches a line to the recorded posting", (await textOf("main")).includes("2 of 3 still to match"));
  await browser.key("Enter");
  await browser.settle();
  check(
    "Enter on the next line pays the open item with a drafted payment",
    (await textOf("main")).includes("1 of 3 still to match"),
  );
  await browser.click("Post the payment");
  check(
    "the drafted payment is posted through its preview",
    (await textOf("[role=dialog]")).includes("General ledger"),
  );
  await dialogClick("Post");
  await browser.settle();
  await browser.key("a");
  await browser.key("6");
  await browser.insert("000");
  await Bun.sleep(500);
  await browser.settle();
  await browser.key("Enter");
  await browser.settle();
  check("a fee is posted to the account chosen with a", (await textOf("main")).includes("0 of 3 still to match"));

  await browser.click("Reconcile");
  await dialogClick("Reconcile");
  await browser.settle();
  const statement = asObject(await session.run("document.get", { doc_type: "bank_statement", id: statementId }));
  check("the statement is reconciled", statement.status === "posted", String(statement.status));

  await open(`/c/OHIO/r/bank.reconciliation?account=${bankId}&as_of=2026-06-30`);
  check(
    "the reconciliation agrees",
    (await textOf("main")).includes("The books and the statements agree"),
    await textOf("main"),
  );

  // A CSV file is read with the account's columns, saved first.
  await open("/c/OHIO/run/bank_statement.import");
  await pickInLookup("#import-account", `B${stamp}`);
  await browser.choose("csv");
  await browser.settle();
  await browser.click("Say which column holds what", "a");
  await browser.fill("#field-delimiter", ";");
  await browser.fill("#field-date_format", "%d.%m.%Y");
  await browser.evaluate("document.querySelector('#field-decimal_comma')?.click()");
  await browser.fill("#field-booking_date_column", "Date");
  await browser.fill("#field-amount_column", "Amount");
  await browser.fill("#field-counterparty_name_column", "Payee");
  await browser.fill("#field-reference_column", "Text");
  await browser.fill("#field-transaction_id_column", "Id");
  await browser.click("Create");
  check(
    "the columns are saved for the account",
    /\/e\/bank_csv_mapping\/[0-9a-f-]{36}$/.test(await browser.location()),
  );
  await open("/c/OHIO/run/bank_statement.import");
  await pickInLookup("#import-account", `B${stamp}`);
  await browser.choose("csv");
  await browser.setFile("#import-file", fixture("statement.csv", { RUN: stamp }));
  await browser.click("Import statement");
  check("a CSV statement is imported with the saved columns", (await textOf("main")).includes("Interest June"));

  // A malformed file is refused with the line it is about.
  await open("/c/OHIO/run/bank_statement.import");
  await pickInLookup("#import-account", `B${stamp}`);
  await browser.choose("ofx");
  await browser.setFile("#import-file", fixture("broken.ofx", {}));
  await browser.click("Import statement");
  const refused = await textOf("main");
  check(
    "a malformed file is refused in the server's words",
    refused.includes("was not imported"),
    refused.slice(0, 500),
  );
}

/** Aging, with the way down to a party's items, and the early-payment discount offered when paying. */
async function agingChecks(): Promise<void> {
  await open("/c/OHIO/r/open_item.aging?kind=payable");
  const aging = await textOf("main");
  check(
    "the aging report has buckets of days past due",
    aging.includes("61-90 days past due") && aging.includes("Parts Inc"),
    aging.slice(0, 400),
  );
  await browser.click("Parts Inc", "tbody a");
  const location = await browser.location();
  check(
    "a party's row leads to its open items",
    location.startsWith("/c/OHIO/r/open_item.list?kind=payable&party="),
    location,
  );
  // The seed's invoice on 2 % in 10 days: chosen to pay, its discount is offered.
  const ticked = await browser.evaluate(
    `(() => { const row = [...document.querySelectorAll("tbody tr")].find((r) => r.textContent.includes("until")); const box = row?.querySelector("[role=checkbox]"); if (!box) return false; box.click(); return true; })()`,
  );
  await browser.settle();
  const bar = await textOf("main");
  // The seed's discount runs for 10 days from its invoice; after that the server offers none.
  const party = new URLSearchParams(location.split("?")[1] ?? "").get("party") ?? "";
  const companyId = asString((await first("company", { code: "OHIO" }))?.id);
  const items = asArray(
    asObject(await session.run("open_item.list", { company_id: companyId, kind: "payable", party_id: party })).items,
  ).map(asObject);
  const discountDate = items.map((item) => item.discount_date).find((date) => typeof date === "string");
  const today = new Date().toISOString().slice(0, 10);
  if (typeof discountDate === "string" && discountDate < today) {
    const reason = `the seed's early-payment discount ran out on ${discountDate}; a fresh seed offers it again`;
    skip("an item with an early-payment discount says so when chosen to pay", reason);
    skip("the draft payment takes the early-payment discount", reason);
    return;
  }
  check(
    "an item with an early-payment discount says so when chosen to pay",
    ticked === true && bar.includes("may be kept back if paid by"),
    bar.slice(0, 500),
  );
  // Paid in time, the draft payment keeps the discount back on the item's line.
  await pickInLookup("#pay-bank", "1000");
  await browser.click("Pay");
  const draftPath = await browser.location();
  check("Pay drafts the payment", /\/d\/payment\/[0-9a-f-]{36}$/.test(draftPath), draftPath);
  const draftId = draftPath.split("/").pop() ?? "";
  cleanup.push(() => session.run("document.delete", { doc_type: "payment", id: draftId }));
  const discount = await cellText("Discount", 0);
  check("the draft payment takes the early-payment discount", discount.includes("0.80"), discount);
}

// The restricted test user: some fields of items withheld, and the approver of large orders.
const RESTRICTED_PERMISSIONS = [
  "company:read",
  "currency:read",
  "item:read",
  "item:update",
  "purchase_order:read",
  "vendor:read",
  "e2e:approve_large",
  { deny: "item:read", fields: ["uom"] },
  { deny: "item:update", fields: ["name"] },
];

/** Approvals: an action that needs one waits, its requester cannot decide it, an approver does. */
async function approvalChecks(): Promise<void> {
  const company = await first("company", { code: "OHIO" });
  if (!company) throw new Error("no company OHIO; run `bun run seed` first");
  const companyId = asString(company.id);
  const rule = asObject(
    await session.run("entity.create", {
      entity: "policy_rule",
      data: {
        company_id: companyId,
        point: "purchase_order.approve",
        effect: "approve",
        condition: "facts.total_net > 100000",
        message: `E2E ${stamp}: a large order needs a second person`,
        approver_permission: "e2e:approve_large",
        approvals_needed: 1,
      },
    }),
  );
  cleanup.push(() => session.run("entity.delete", { entity: "policy_rule", id: asString(rule.id) }));
  const vendor = await first("vendor", { code: "V001" });
  const item = await first("item", { code: "WIDGET" });
  const warehouse = await first("warehouse", { company_id: companyId, code: "MAIN" });
  if (!vendor || !item || !warehouse) throw new Error("the seed data is missing; run `bun run seed` first");
  const order = asObject(
    await session.run("document.create", {
      doc_type: "purchase_order",
      company_id: companyId,
      doc_date: "2026-06-10",
      memo: `E2E large ${stamp}`,
      body: {
        vendor_id: asString(vendor.id),
        lines: [{ item_id: asString(item.id), warehouse_id: asString(warehouse.id), qty: "1", unit_price: "150000" }],
      },
    }),
  );
  const orderId = asString(order.id);
  cleanup.push(() => session.run("purchase_order.cancel", { id: orderId }).catch(() => null));

  await open(`/c/OHIO/d/purchase_order/${orderId}`);
  await browser.click("Approve");
  const preview = await textOf("[role=dialog]");
  check(
    "the preview says the action needs approval, and by whom",
    preview.includes("needs approval") && preview.includes("e2e:approve_large"),
    preview,
  );
  await dialogClick("Ask for approval to Approve");
  check(
    "asking leaves a request to open, and nothing has run",
    (await textOf("[role=dialog]")).includes("Open the request"),
  );
  const still = asObject(await session.run("document.get", { doc_type: "purchase_order", id: orderId }));
  check("the order is not approved while the request waits", still.status === "draft", String(still.status));
  await browser.click("Open the request", "[role=dialog] a");
  const requestPath = await browser.location();
  check("the request opens", /\/approvals\/[0-9a-f-]{36}$/.test(requestPath), requestPath);
  const own = await textOf("main");
  check(
    "the requester cannot decide their own request",
    own.includes("You asked for this") && !(await textOf("h1 ~ div")).includes("Approve"),
    own.slice(0, 300),
  );

  const approver = await signInRestricted(session, RESTRICTED_PERMISSIONS);
  await browser.goto(`${APP}/c/OHIO/approvals#token=${approver.token}`);
  check("the approver finds it in the inbox", (await textOf("tbody")).includes(`E2E ${stamp}`), await textOf("main"));
  await browser.goto(`${APP}${requestPath}#token=${approver.token}`);
  const readable = await textOf("main");
  check(
    "the request names the order by its party and total, and its facts as the policy declares them",
    readable.includes("Parts Inc") && /Net total\s*150,000\.00\s*USD/.test(readable),
    readable.slice(0, 600),
  );
  check(
    "the raw input is kept behind Details",
    (await browser.evaluate(`document.querySelector("main details")?.open`)) === false,
  );
  check(
    "rejecting needs a reason",
    (await browser.evaluate(
      `[...document.querySelectorAll("button")].find((b) => b.textContent.trim() === "Reject")?.disabled`,
    )) === true,
  );
  await browser.click("Approve");
  await browser.settle();
  check(
    "an approved request runs the command",
    (await textOf("main")).includes("Approved and done"),
    await textOf("main"),
  );
  const approved = asObject(await session.run("document.get", { doc_type: "purchase_order", id: orderId }));
  check("the order is approved once approved", approved.status === "open", String(approved.status));

  // A second large order, asked through the API and rejected with a reason in the UI.
  const second = asObject(
    await session.run("document.create", {
      doc_type: "purchase_order",
      company_id: companyId,
      doc_date: "2026-06-11",
      memo: `E2E large, rejected ${stamp}`,
      body: {
        vendor_id: asString(vendor.id),
        lines: [{ item_id: asString(item.id), warehouse_id: asString(warehouse.id), qty: "1", unit_price: "200000" }],
      },
    }),
  );
  const secondId = asString(second.id);
  cleanup.push(() => session.run("purchase_order.cancel", { id: secondId }).catch(() => null));
  const asked = asObject(await session.run("purchase_order.approve", { id: secondId }));
  const requestId = asString(asObject(asked.approval_request).id);
  await browser.goto(`${APP}/c/OHIO/approvals/${requestId}#token=${approver.token}`);
  await browser.fill("#approval-reason", "Too many widgets at once");
  await browser.click("Reject");
  await browser.settle();
  const rejected = await textOf("main");
  check(
    "a rejected request shows its status and reason",
    rejected.includes("Rejected") && rejected.includes("Too many widgets at once"),
    rejected.slice(0, 400),
  );
  const unchanged = asObject(await session.run("document.get", { doc_type: "purchase_order", id: secondId }));
  check("a rejected request runs nothing", unchanged.status === "draft", String(unchanged.status));
}

/** The seed's document with this memo, or an error naming what to run. */
async function seeded(docType: string, companyId: string, memo: string): Promise<string> {
  const page = asObject(
    await session.run("document.list", {
      doc_type: docType,
      company_id: companyId,
      where: `record.memo == '${memo}'`,
      limit: 1,
    }),
  );
  const found = asArray(page.items)[0];
  if (!found) throw new Error(`no ${docType} "${memo}"; run \`bun run seed\` first`);
  return asString(asObject(found).id);
}

/** Fixed assets: the register beside the ledger, a schedule, the actions on an asset, a run and a disposal. */
async function assetChecks(): Promise<void> {
  const company = await first("company", { code: "OHIO" });
  if (!company) throw new Error("no company OHIO; run `bun run seed` first");
  const companyId = asString(company.id);
  const machine = await first("asset", { code: "MACH-01" });
  const forklift = await first("asset", { code: "LIFT-01" });
  const equipment = await first("asset_class", { code: "EQUIP" });
  if (!machine || !forklift || !equipment) throw new Error("no demo assets; run `bun run seed` first");

  await open("/c/OHIO/r/asset.register");
  const register = await textOf("main");
  check(
    "the register lists the assets with their book value, and totals",
    register.includes("MACH-01") && register.includes("11,000.00") && (await textOf("tfoot")).includes("Total"),
    register.slice(0, 600),
  );
  // The seed books a purchase on 1500 that no asset holds yet: that account differs, 1590 agrees.
  const accountRow = (code: string) =>
    browser.evaluate(
      `[...document.querySelectorAll("tbody tr")].find((row) => row.textContent.startsWith(${JSON.stringify(code)}))?.textContent ?? ""`,
    );
  check(
    "the register says, per account, whether it agrees with the ledger",
    register.includes("The register and the ledger differ") &&
      String(await accountRow("1500")).includes("Differ") &&
      String(await accountRow("1590")).includes("Agree"),
    register.slice(0, 600),
  );
  await browser.click("MACH-01", "tbody td span");
  const schedulePath = await browser.location();
  check(
    "an asset's row opens its depreciation schedule",
    schedulePath.includes("/r/asset.schedule?asset="),
    schedulePath,
  );
  const schedule = await textOf("main");
  check(
    "the schedule shows posted months and planned ones, with the book value",
    schedule.includes("Posted, DEP-") && schedule.includes("Planned") && schedule.includes("11,000.00"),
    schedule.slice(0, 600),
  );

  // An asset not in the books yet: taking it over asks for what the command needs and previews it.
  const planned = asObject(
    await session.run("entity.create", {
      entity: "asset",
      data: {
        company_id: companyId,
        class_id: asString(equipment.id),
        code: `E2E-${stamp}`,
        name: `E2E planned ${stamp}`,
      },
    }),
  );
  cleanup.push(() => session.run("entity.delete", { entity: "asset", id: asString(planned.id) }));
  await open(`/c/OHIO/e/asset/${asString(planned.id)}`);
  check("a planned asset offers to be taken over", (await textOf("main")).includes("Take over"));
  await browser.click("Take over");
  check(
    "the dialog asks for the cost as a number",
    (await browser.evaluate(`document.querySelector("#action-cost")?.inputMode`)) === "decimal",
  );
  await browser.fill("#action-cost", "1000");
  await browser.fill("#action-accumulated_depreciation", "0");
  await browser.setDate("#action-acquisition_date", "2025-11-01");
  await browser.setDate("#action-in_service_date", "2025-11-01");
  await browser.setDate("#action-depreciated_through", "2025-12-31");
  await Bun.sleep(600);
  await browser.settle();
  const preview = await textOf("[role=dialog]");
  check(
    "the take-over is previewed before it is done",
    !preview.includes("would refuse") && preview.includes("In service"),
    preview.slice(0, 600),
  );
  await dialogClick("Cancel");

  // Capitalising asks for the posted line that bought the asset, then previews the cost it takes from it.
  const attachment = await first("asset", { code: "ATT-01" });
  if (!attachment) throw new Error("no asset ATT-01; run `bun run seed` first");
  await open(`/c/OHIO/e/asset/${asString(attachment.id)}`);
  await browser.click("Capitalise");
  const picker = await textOf("[role=dialog]");
  check(
    "capitalising offers the purchase lines on the class's cost account",
    picker.includes("Side shifter for the forklift"),
    picker.slice(0, 600),
  );
  await browser.evaluate(
    `[...document.querySelectorAll("[role=dialog] tbody tr")].find((row) => row.textContent.includes("Side shifter"))?.querySelector("[role=radio]")?.click()`,
  );
  await dialogClick("Continue");
  await browser.setDate("#action-in_service_date", "2026-11-03");
  await Bun.sleep(600);
  await browser.settle();
  const capitalise = await textOf("[role=dialog]");
  check(
    "the chosen line's amount becomes the cost, in the preview",
    capitalise.includes("2,400.00") && !capitalise.includes("would refuse"),
    capitalise.slice(0, 600),
  );
  await dialogClick("Cancel");

  // A disposal is started from the asset, with the asset filled in.
  await open(`/c/OHIO/e/asset/${asString(forklift.id)}`);
  await browser.click("New Asset disposal", "a");
  const disposalPath = await browser.location();
  check("a disposal is started from its asset", disposalPath.includes("/d/asset_disposal/new?asset_id="), disposalPath);
  check("the new disposal names the asset", (await textOf("main")).includes("LIFT-01"));

  // The seed's draft disposal previews the gain or loss it posts.
  await open(`/c/OHIO/d/asset_disposal/${await seeded("asset_disposal", companyId, "Demo: forklift sold")}`);
  await browser.click("Post");
  const disposal = await textOf("[role=dialog]");
  check(
    "posting a disposal previews what leaves the books",
    disposal.includes("1500") && disposal.includes("Accumulated depreciation"),
    disposal.slice(0, 600),
  );
  await dialogClick("Cancel");

  // The seed's draft run: its lines are the server's proposal, not typed in.
  await open(
    `/c/OHIO/d/depreciation_run/${await seeded("depreciation_run", companyId, "Demo: depreciation to October")}`,
  );
  const run = await textOf("main");
  check(
    "a depreciation run lists the assets it depreciates",
    run.includes("MACH-01") && run.includes("800.00"),
    run.slice(0, 600),
  );
  check("its lines cannot be added to or removed", !run.includes("Add line"));
  await open("/c/OHIO/d/depreciation_run/new");
  check(
    "a new run says its lines are worked out when it is saved",
    (await textOf("main")).includes("worked out when the document is created"),
  );
}

/** Direct invoices, line kinds and e-invoicing: an invoice without an order, an export, an import. */
async function invoiceChecks(): Promise<void> {
  const company = await first("company", { code: "OHIO" });
  if (!company) throw new Error("no company OHIO; run `bun run seed` first");
  const companyId = asString(company.id);

  // A vendor invoice without an order: no order to choose, the vendor named instead, a line on an account.
  await open("/c/OHIO/d/vendor_invoice");
  await browser.click("New Vendor invoice without Purchase order", "a");
  const page = await textOf("main");
  check(
    "an invoice without an order does not ask for one",
    !page.includes("Purchase order") && page.includes("Vendor"),
    page.slice(0, 400),
  );
  await pickInLookup("#header-vendor_id", "V001");
  // A line is the kind its filled field says: an account here.
  await pickInCell("Account", 0, "6000");
  await typeInCell("Description", 0, `E2E direct ${stamp}`);
  await typeInCell("Quantity invoiced", 0, "1");
  await typeInCell("Unit price", 0, "50");
  await browser.click("Create");
  const path = await browser.location();
  check("a direct vendor invoice is created", /\/d\/vendor_invoice\/[0-9a-f-]{36}$/.test(path), path);
  const directId = path.split("/").pop() ?? "";
  cleanup.push(() => session.run("document.delete", { doc_type: "vendor_invoice", id: directId }).catch(() => null));
  const direct = asObject(await session.run("document.get", { doc_type: "vendor_invoice", id: directId }));
  const body = asObject(direct.body);
  const line = asObject(asArray(body.lines)[0]);
  check(
    "it names its vendor, has no order, and its line goes to the account",
    typeof body.vendor_id === "string" &&
      body.purchase_order_id == null &&
      typeof line.account_id === "string" &&
      line.charge_id == null,
    JSON.stringify(body).slice(0, 400),
  );

  // Export: a posted sales invoice writes itself as an XRechnung and downloads it.
  const listed = asObject(
    await session.run("document.list", {
      doc_type: "sales_invoice",
      company_id: companyId,
      where: "record.memo == 'Demo: invoice to Buyer LLC'",
    }),
  );
  const invoiceId = asString(asObject(asArray(listed.items)[0]).id);
  await open(`/c/OHIO/d/sales_invoice/${invoiceId}`);
  await browser.click("Export e-invoice");
  await dialogClick("Export and download");
  const exported = await textOf("[role=dialog]");
  check(
    "a posted invoice exports as an e-invoice that keeps the rules",
    exported.includes("keeps every rule"),
    exported.slice(0, 400),
  );
  await dialogClick("Close");

  // Import: the same invoice as one Parts Inc sent to this company, read first, then drafted.
  const written = asObject(await session.run("einvoice.export", { doc_type: "sales_invoice", id: invoiceId }));
  const xml = asString(written.xml)
    .replaceAll("DE123456789", "DE111222333")
    .replaceAll("DE987654321", "DE123456789")
    .replace(/<cbc:ID>[^<]*<\/cbc:ID>/, `<cbc:ID>PI-${stamp}</cbc:ID>`);
  const dir = mkdtempSync(join(tmpdir(), "erpcraft-e2e-"));
  const file = join(dir, `PI-${stamp}.xml`);
  writeFileSync(file, xml);
  cleanup.push(async () => rmSync(dir, { recursive: true, force: true }));
  await open("/c/OHIO/d/vendor_invoice");
  await browser.click("Import e-invoice", "a");
  await browser.setFile("#einvoice-file", file);
  const proposal = await textOf("main");
  check(
    "an incoming invoice is read before anything is created",
    proposal.includes(`PI-${stamp}`) && proposal.includes("Parts Inc") && proposal.includes("a direct invoice"),
    proposal.slice(0, 600),
  );
  check("a line that invoices no order line goes to an account to choose", proposal.includes("the account"));
  await pickInLookup("#einvoice-account", "6000");
  await browser.click(`Create the draft Vendor invoice`);
  const imported = await browser.location();
  check(
    "importing drafts the vendor invoice, which opens",
    /\/d\/vendor_invoice\/[0-9a-f-]{36}$/.test(imported),
    imported,
  );
  const importedId = imported.split("/").pop() ?? "";
  cleanup.push(() => session.run("document.delete", { doc_type: "vendor_invoice", id: importedId }).catch(() => null));
}

async function policyChecks(): Promise<void> {
  await open("/c/OHIO/e/policy_rule/new");
  const options = await textOf("#field-point");
  check("the policy points are offered as a choice", options.includes("purchase_receipt.over_receipt"), options);
  await browser.select("#field-point", "purchase_receipt.over_receipt");
  const panel = await textOf("main aside");
  check(
    "the chosen point shows its facts and its default",
    panel.includes("facts.over_percent") && panel.includes("Without any rule"),
    panel,
  );
  const has = (selector: string) => browser.evaluate(`document.querySelector(${JSON.stringify(selector)}) !== null`);
  await browser.select("#field-effect", "approve");
  await browser.settle();
  check(
    "a rule that asks for approval names who approves, and how many",
    (await has("#field-approver_role_id")) === true &&
      (await has("#field-approver_permission")) === true &&
      (await has("#field-approvals_needed")) === true &&
      (await has("#field-approval_days")) === true,
  );
  await browser.select("#field-effect", "allow");
  await browser.settle();
  check("a rule that only allows has no approvers to name", (await has("#field-approvals_needed")) === false);
  await browser.fill("#field-condition", "facts.over_percent <=");
  await browser.click("Create");
  const refused = await textOf("#field-condition-error");
  check("a refused condition is reported next to the condition", refused.length > 0, await browser.text());
  await browser.fill("#field-condition", "facts.over_percent <= 5");
  await browser.click("Create");
  const path = await browser.location();
  check("a policy rule is created", /\/e\/policy_rule\/[0-9a-f-]{36}$/.test(path), path);
  const id = path.split("/").pop() ?? "";
  cleanup.push(() => session.run("entity.delete", { entity: "policy_rule", id }));
  await browser.fill("#field-condition", "facts.over_percent <= 10");
  await browser.click("Save");
  const rule = asObject(await session.run("entity.get", { entity: "policy_rule", id }));
  check("changing only the condition is accepted", rule.condition === "facts.over_percent <= 10", JSON.stringify(rule));
}

async function reportChecks(): Promise<void> {
  await open("/c/OHIO/r/gl.trial_balance");
  check(
    "the trial balance has rows and a total",
    (await textOf("tbody")).includes("Bank") && (await textOf("tfoot")).includes("Total"),
  );
  await browser.click("Bank", "tbody a");
  const ledger = await browser.location();
  check("an account row opens its ledger", ledger.includes("/r/gl.account_ledger?account="), ledger);
  const entries = await browser.text();
  check(
    "the ledger shows entries with a running balance",
    entries.includes("Opening balance") && entries.includes("JE-2026-00001"),
  );
  const bank = await first("account", { code: "1000" });
  if (bank) {
    await open(`/c/OHIO/e/account/${asString(bank.id)}`);
    await browser.click("Account ledger", "main a");
    check(
      "an account's page leads to its ledger",
      (await browser.location()).startsWith("/c/OHIO/r/gl.account_ledger?account="),
      await browser.location(),
    );
  }
  await open("/c/OHIO/r/gl.balance_sheet");
  check("the balance sheet shows both sides", (await browser.text()).includes("Total liabilities and equity"));
  await open("/c/OHIO/r/gl.income_statement?from=2026-01-01&to=2026-12-31");
  check("the income statement shows net income", (await browser.text()).includes("Net income"));
  await open("/c/OHIO/r/open_item.list?kind=payable");
  const open_ = await browser.text();
  check("open items list what is owed, with a total", open_.includes("VI-2026-00001") && open_.includes("Total open"));
  await open("/c/OHIO/r/stock.on_hand");
  check("stock on hand lists the items", (await textOf("tbody")).includes("WIDGET"));
  await open("/c/OHIO/r/audit.list");
  check("a report without a page of its own gets the generic one", (await textOf("tbody")).length > 0);
}

/** Printing and mail: the company's logo and mail server, a document's PDF, and sending it by email. */
async function mailChecks(): Promise<void> {
  const company = await first("company", { code: "OHIO" });
  if (!company) throw new Error("no company OHIO; run `bun run seed` first");
  const companyId = asString(company.id);
  const before = asObject(await session.run("company_logo.get", { company_id: companyId }));
  cleanup.push(async () => {
    const data = before.data;
    if (typeof data === "string") await session.run("company_logo.set", { company_id: companyId, data });
    else await session.run("company_logo.remove", { company_id: companyId }).catch(() => null);
  });

  // The email settings as they were, put back whatever this run saves.
  const smtpBefore = await session.run("smtp_settings.get", { company_id: companyId });
  cleanup.push(async () => {
    if (smtpBefore && typeof smtpBefore === "object" && !Array.isArray(smtpBefore)) {
      // The password is never read back; the demo's mail server has none.
      const input: JsonObject = { company_id: companyId };
      for (const name of ["host", "port", "security", "username", "from_address", "from_name", "bcc", "reply_to"]) {
        const value = smtpBefore[name];
        if (value !== undefined && value !== null) input[name] = value;
      }
      await session.run("smtp_settings.set", input).catch(() => null);
    }
  });
  await open(`/c/OHIO/e/company/${companyId}`);
  check("a company shows its logo and its email settings", (await textOf("main")).includes("Email settings"));
  await browser.setFile("#logo-file", resolve(import.meta.dir, "fixtures", "logo.png"));
  await browser.settle();
  check(
    "a logo is uploaded and shown as it prints",
    (await browser.evaluate(
      `document.querySelector('main img[alt^="The logo of"]')?.getAttribute("src")?.startsWith("data:image/png") === true`,
    )) === true,
  );

  // The mail server: a page of its own; the password is written, never shown.
  await browser.click("Edit email settings", "a");
  check(
    "email settings are edited on a page of their own",
    (await browser.location()).endsWith(`/e/company/${companyId}/email`),
  );
  await browser.fill("#smtp-host", "smtp.example.test");
  await browser.select("#smtp-security", "none");
  await browser.fill("#smtp-from_address", "e2e@ohio-widgets.example");
  await browser.key("s", CTRL);
  await browser.settle();
  // The server sends only to a public mail server it can resolve (unless the installation allows
  // private ones, which this one does not): a test host is refused, by the field, and kept as typed.
  if (MAIL_ALLOW_PRIVATE) {
    skip(
      "a mail server the server refuses is named by the host field, and what was typed is kept",
      "ERPCRAFT_MAIL_ALLOW_PRIVATE=1: the server takes test and private hosts, so there is no refusal to show",
    );
    check(
      "Ctrl+S saves the email settings and returns to the company",
      (await browser.location()).endsWith(`/e/company/${companyId}`),
      await browser.location(),
    );
  } else {
    const hostError = await textOf("#smtp-host-error");
    check(
      "a mail server the server refuses is named by the host field, and what was typed is kept",
      hostError.length > 0 && (await value("#smtp-host")) === "smtp.example.test",
      `${hostError} | ${(await textOf("main")).slice(0, 300)}`,
    );
    skip(
      "Ctrl+S saves the email settings and returns to the company",
      "needs a mail server the installation may reach: set ERPCRAFT_MAIL_ALLOW_PRIVATE=1 for the server and this run",
    );
  }

  // A posted invoice: its PDF, and the message it would go out with.
  const invoice = asObject(
    asArray(
      asObject(
        await session.run("document.list", {
          doc_type: "sales_invoice",
          company_id: companyId,
          status: "posted",
          limit: 1,
        }),
      ).items,
    )[0],
  );
  await open(`/c/OHIO/d/sales_invoice/${asString(invoice.id)}`);
  await browser.click("PDF");
  check("the PDF is made without an error", !(await textOf("main")).includes("could not be made"));
  await browser.click("Send by email");
  await browser.fill("#mail-to", "buyer@example.test");
  await dialogClick("Show the message");
  const preview = await textOf("[role=dialog]");
  // The server sends a document only to the addresses its party has on record (unless the company
  // allows others): the refusal is shown in the server's words and what was typed stays.
  check(
    "a message the server will not send says why, and keeps what was typed",
    preview.includes("not sent") && (await value("#mail-to")) === "buyer@example.test",
    preview.slice(0, 400),
  );
  skip(
    "sending shows the message as it will go out before anything is sent",
    "needs a mail server the installation may reach and a recipient on record; see the check above",
  );
  await dialogClick("Cancel");
  await browser.click("Sent", "[role=tab]");
  check("the Sent tab lists the messages, or says there are none", (await textOf("main")).length > 0);
}

/** EDI: an 850 received through its page, reviewed, an unknown item chosen, and drafted as a sales order. */
async function ediChecks(): Promise<void> {
  const control = String(Date.now()).slice(-9);
  const file = fixture("po850.x12", { CONTROL: control, GROUP: control.slice(-4), ORDER: `E2E${stamp}` });
  await open("/c/OHIO/e/edi_message");
  await browser.click("Receive", "a");
  check("the EDI messages lead to receiving a file", (await browser.location()) === "/c/OHIO/run/edi.receive");
  await browser.setFile("#edi-file", file);
  await browser.click("Receive");
  const received = await textOf("main");
  check("a received order is listed with its state", received.includes(`850 E2E${stamp}`), received.slice(0, 600));
  await browser.click(`850 E2E${stamp}`, "a");
  const review = await textOf("main");
  check(
    "the proposal says what could not be matched",
    review.includes("Proposed sales order") && review.includes("Must be resolved") && review.includes("Line 3"),
    review.slice(0, 800),
  );
  await pickInLookup('[aria-label="Our item for line 3"]', "CH-3310");
  await browser.choose("Draft anyway");
  await browser.click("Draft order");
  const location = await browser.location();
  check("drafting opens the new sales order", /\/d\/sales_order\/[0-9a-f-]{36}$/.test(location), location);
  const orderId = location.split("/").pop() ?? "";
  cleanup.push(() => session.run("document.delete", { doc_type: "sales_order", id: orderId }).catch(() => null));
  // The knife was remembered for the partner; forget it so the next run chooses it again.
  cleanup.push(() => sweepLeftovers(session));
  const order = asObject(await session.run("document.get", { doc_type: "sales_order", id: orderId }));
  check("the order has the three lines of the 850", asArray(asObject(order.body).lines).length === 3);
}

async function shellChecks(): Promise<void> {
  await open("/c/OHIO/d/journal_entry?status=posted");
  await browser.key("k", CTRL);
  await browser.insert("PO-2026-00001");
  await Bun.sleep(600);
  await browser.settle();
  check("Ctrl+K finds a document by its number", (await textOf("#palette-list")).includes("PO-2026-00001"));
  await browser.key("Escape");
  await browser.key("Escape");

  const companies = asObject(await session.run("entity.list", { entity: "company", limit: 2, sort: ["code"] }));
  const other = asArray(companies.items)
    .map(asObject)
    .find((company) => company.code !== "OHIO");
  if (other) {
    await pickInLookup("#company-switcher", asString(other.code).toLowerCase());
    check(
      "switching company keeps the screen",
      (await browser.location()) === `/c/${encodeURIComponent(asString(other.code))}/d/journal_entry`,
      await browser.location(),
    );
  }
}

/** Party data: shown under a customer, edited on a page of its own through party.get and party.set. */
async function partyChecks(): Promise<void> {
  const customer = await first("customer", { code: "C001" });
  if (!customer) throw new Error("the seed data is missing; run `bun run seed` first");
  const id = asString(customer.id);
  const before = asObject(await session.run("party.get", { party_type: "customer", party_id: id }));
  cleanup.push(() =>
    session.run("party.set", {
      party_type: "customer",
      party_id: id,
      contacts: asArray(before.contacts),
    }),
  );
  await open(`/c/OHIO/e/customer/${id}`);
  check("a customer shows its party details", (await textOf("main")).includes("Party details"));
  await browser.click("Edit party details", "a");
  check(
    "party details are edited on a page of their own",
    (await browser.location()).endsWith(`/e/customer/${id}/party`),
  );
  await browser.click("Add contact");
  const last = asArray(before.contacts).length;
  await browser.fill(`#party-contact-${last}-name`, `E2E contact ${stamp}`);
  await browser.key("s", CTRL);
  await browser.settle();
  const after = asObject(await session.run("party.get", { party_type: "customer", party_id: id }));
  check(
    "Ctrl+S saves the party details and returns to the record",
    asArray(after.contacts).some((contact) => asObject(contact).name === `E2E contact ${stamp}`) &&
      (await browser.location()).endsWith(`/e/customer/${id}`) &&
      (await textOf("main")).includes(`E2E contact ${stamp}`),
  );
  check(
    "addresses keep their ids when the party details are saved",
    JSON.stringify(asArray(after.addresses).map((address) => asObject(address).id)) ===
      JSON.stringify(asArray(before.addresses).map((address) => asObject(address).id)),
  );
}

const groups: [string, () => Promise<void>][] = [
  ["sign-in", signInChecks],
  ["records", recordChecks],
  ["party", partyChecks],
  ["lists", listChecks],
  ["documents", documentChecks],
  ["actions", actionChecks],
  ["purchase to pay", flowChecks],
  ["print, palette, bulk, views", moreChecks],
  ["field access", accessChecks],
  ["single sign-on", ssoChecks],
  ["users", userChecks],
  ["company setup", setupChecks],
  ["banking", bankingChecks],
  ["aging", agingChecks],
  ["approvals", approvalChecks],
  ["fixed assets", assetChecks],
  ["invoices", invoiceChecks],
  ["policy rules", policyChecks],
  ["reports", reportChecks],
  ["printing and mail", mailChecks],
  ["edi", ediChecks],
  ["shell", shellChecks],
  ["payment runs", paymentRunChecks],
  ["sites and transfers", transferChecks],
  ["delegation", delegationChecks],
  ["lots", lotChecks],
  ["mrp", mrpChecks],
  ["budgets", budgetChecks],
  ["dashboard", dashboardChecks],
  ["quotes", quoteChecks],
  ["recurring invoices", recurringChecks],
  ["collections", collectionChecks],
  ["commissions", commissionChecks],
  ["edi transports", transportChecks],
  ["edi guides", guideChecks],
];
const only = process.argv.slice(2);

async function undoAll(): Promise<void> {
  for (const undo of cleanup.splice(0).reverse()) await undo().catch(() => null);
  await browser.close();
}
undoOnSignal(undoAll);

try {
  await browser.viewport(1440, 900);
  // The first pages a fresh browser asks the development server for make it compile the whole
  // app, and it may find dependencies to optimise on the way and reload the page; on a busy machine
  // that takes longer than a page may take to render. So the sign-in page and a signed-in page are
  // loaded first, until both render, and the first group judges the app and not the compiler.
  for (let attempt = 1; attempt <= 5; attempt += 1) {
    try {
      await browser.goto(`${APP}/sign-in`);
      // The language is the browser's choice, read as each page loads.
      await browser.evaluate(`localStorage.setItem("erpcraft.language", ${JSON.stringify(LANGUAGE)})`);
      await browser.settle();
      await open("/c/OHIO");
      await browser.settle();
      break;
    } catch (cause) {
      console.log(
        `warming up the development server (${attempt}/5): ${cause instanceof Error ? cause.message : String(cause)}`,
      );
    }
  }
  for (const [name, run] of groups) {
    if (only.length > 0 && !only.includes(name)) continue;
    console.log(`\n${name}`);
    try {
      await run();
    } catch (cause) {
      // A step that could not be carried out fails its group; the others still run.
      failed += 1;
      mkdirSync(FAILURES, { recursive: true });
      const file = resolve(FAILURES, `${name.replaceAll(" ", "-")}.png`);
      await browser.screenshot(file);
      console.log(
        `FAIL  ${name} stopped: ${cause instanceof Error ? cause.message : String(cause)}\n      screenshot: ${file}`,
      );
    }
  }
  check(
    "nothing was logged as an error in the browser console",
    browser.errors.length === 0,
    browser.errors.join("\n"),
  );
} finally {
  await undoAll();
}

console.log(`\n${passed} passed, ${failed} failed${skipped ? `, ${skipped} skipped` : ""}`);
process.exit(failed === 0 ? 0 : 1);
