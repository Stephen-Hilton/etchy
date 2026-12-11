import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { open } from "@tauri-apps/plugin-dialog";

const MIB = 1024 * 1024;
const GB = 1e9;
const COLORS = ["#d9822b", "#2f9e94", "#6d7fe8", "#cf5f86", "#7fa53a", "#a87bd9", "#3f97d6", "#b8941f"];
const BOOT_EXTS = ["iso", "img", "dd", "vhd", "vhdx", "zip", "gz", "xz"];

const app = document.getElementById("app");
const modalRoot = document.getElementById("modal-root");

const S = {
  caps: null,
  drives: [],
  drive: null,
  name: "",
  scheme: "gpt",
  parts: [],
  view: "drives",
  build: null,
  tab: "build",
  catalog: null,
  catalogError: null,
  dl: null,
  dlError: null,
  showRemoved: false,
  about: "",
};
let nextUid = 1;
let driveTimer = null;

// ---------- small helpers ----------

function h(tag, attrs, ...kids) {
  const el = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs || {})) {
    if (v == null || v === false) continue;
    if (k.startsWith("on")) el.addEventListener(k.slice(2), v);
    else if (k === "class") el.className = v;
    else if (k === "style") for (const [prop, val] of Object.entries(v)) el.style.setProperty(prop, val);
    else if (k in el) el[k] = v;
    else el.setAttribute(k, v === true ? "" : v);
  }
  for (const kid of kids.flat()) {
    if (kid == null || kid === false) continue;
    el.append(kid.nodeType ? kid : document.createTextNode(String(kid)));
  }
  return el;
}

const gb = (bytes, digits = 2) => (bytes / GB).toFixed(digits);
const sizeText = (bytes) => (bytes >= GB ? `${gb(bytes)} GB` : bytes >= 1e6 ? `${Math.round(bytes / 1e6)} MB` : bytes >= 1e3 ? `${Math.round(bytes / 1e3)} KB` : `${bytes} bytes`);
const baseName = (path) => path.split(/[\\/]/).filter(Boolean).pop() || path;
const floorMib = (bytes) => Math.floor(bytes / MIB) * MIB;
const ceilMib = (bytes) => Math.ceil(bytes / MIB) * MIB;
const errText = (e) => (typeof e === "string" ? e : e?.message || String(e));

let toastTimer;
function toast(msg) {
  const t = document.getElementById("toast");
  t.textContent = msg;
  t.classList.add("show");
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => t.classList.remove("show"), 3500);
}

function modal(build) {
  return new Promise((resolve) => {
    const close = (value) => {
      modalRoot.replaceChildren();
      resolve(value);
    };
    const box = h("div", { class: "modal" }, build(close));
    const back = h("div", { class: "backdrop", onmousedown: (e) => e.target === back && close(null) }, box);
    modalRoot.replaceChildren(back);
    box.querySelector("[autofocus]")?.focus();
  });
}

// ---------- model helpers ----------

const fsInfo = (id) => S.caps.filesystems.find((f) => f.id === id);
const defaultFs = () => S.caps.filesystems.find((f) => f.available)?.id || "exfat";
const isRaw = (p) => p.bootable && p.boot?.info?.mode === "raw";
const rawBoot = () => S.parts.find(isRaw);

function overhead() {
  if (rawBoot()) return S.parts.length > 1 ? S.caps.raw_overhead_bytes : 0;
  return S.scheme === "gpt" ? S.caps.gpt_overhead_bytes : S.caps.mbr_overhead_bytes;
}
const capacity = () => floorMib(S.drive.size_bytes - overhead());
const used = () => S.parts.reduce((a, p) => a + p.bytes, 0);
const free = () => capacity() - used();

function minBytes(p) {
  if (isRaw(p)) return p.bytes;
  const base = fsInfo(p.fs)?.min_bytes || 16 * MIB;
  if (p.bootable && p.boot?.info?.mode === "extract") {
    return Math.max(base, ceilMib(p.boot.info.size_bytes * 1.05 + 48 * MIB));
  }
  return base;
}

function cleanName(name, fs) {
  const f = fsInfo(fs);
  if (!f) return name;
  const s = f.uppercase ? name.toUpperCase().replace(/[^A-Z0-9 _-]/g, "") : name.replace(/[\/\\:*?"<>|]/g, "");
  return s.slice(0, f.max_name);
}

function newPart(bytes) {
  let n = S.parts.length + 1;
  while (S.parts.some((p) => p.name === `PART${n}`)) n++;
  return { uid: nextUid++, name: `PART${n}`, bytes, fs: defaultFs(), bootable: false, immutable: false, content: [], boot: null };
}

function addPartition() {
  const f = free();
  const min = fsInfo(defaultFs()).min_bytes;
  if (f >= min) {
    S.parts.push(newPart(f));
  } else {
    const donor = S.parts.filter((p) => !isRaw(p)).sort((a, b) => b.bytes - a.bytes)[0];
    if (!donor || donor.bytes / 2 < Math.max(min, minBytes(donor))) return toast("No room left for another partition");
    const half = floorMib(donor.bytes / 2);
    donor.bytes -= half;
    S.parts.push(newPart(half));
  }
  render();
}

function validate() {
  const errs = [];
  if (!S.parts.length) errs.push("Add at least one partition.");
  const seen = new Set();
  const raw = rawBoot();
  for (const p of S.parts) {
    const label = p.name || "(unnamed)";
    if (p.bootable) {
      if (!p.content.length) errs.push(`${label}: choose a boot image.`);
      else if (p.boot?.status === "loading") errs.push(`${label}: still inspecting the boot image.`);
      else if (p.boot?.status === "password") errs.push(`${label}: the boot image zip needs its password.`);
      else if (p.boot?.status !== "ok") errs.push(`${label}: ${p.boot?.error || "the boot image could not be read"}.`);
    }
    if (isRaw(p)) continue;
    const f = fsInfo(p.fs);
    if (!f || !f.available) {
      errs.push(`${label}: choose a file system.`);
      continue;
    }
    if (!p.name.trim()) errs.push("Every partition needs a name.");
    else if (p.name !== p.name.trim()) errs.push(`${label}: the name cannot start or end with a space.`);
    const key = p.name.toLowerCase();
    if (p.name && seen.has(key)) errs.push(`Two partitions are named "${p.name}".`);
    seen.add(key);
    if (p.bytes < minBytes(p)) {
      errs.push(
        p.bootable
          ? `${label}: needs at least ${sizeText(minBytes(p))} to hold the image's files.`
          : `${label}: ${f.label} needs at least ${sizeText(f.min_bytes)}.`,
      );
    }
    if (p.fs === "apfs" && (raw ? raw.boot.info.table === "mbr" : S.scheme === "mbr")) errs.push(`${label}: APFS needs a GPT drive.`);
    if (!p.bootable) {
      for (const c of p.content) {
        if (!c.exists) errs.push(`${label}: ${baseName(c.path)} was not found.`);
        else if (c.kind === "zip" && c.extract && c.encrypted && !c.password) errs.push(`${label}: ${baseName(c.path)} is password protected.`);
      }
      const total = p.content.reduce((a, c) => a + (c.bytes || 0), 0);
      if (total > p.bytes) errs.push(`${label}: content (${sizeText(total)}) is larger than the partition.`);
    }
  }
  if (raw) {
    const extra = S.parts.length - 1;
    const info = raw.boot.info;
    if (extra > 0 && info.table === "none") errs.push("This boot image has no partition table, so it cannot share the drive with other partitions.");
    else if (extra > info.free_slots) errs.push(`This boot image's partition table only has room for ${info.free_slots} more partition(s).`);
    if (S.drive.block_size !== 512) errs.push("Raw boot images need a drive with 512-byte sectors.");
  } else if (S.scheme === "mbr" && S.parts.length > 4) {
    errs.push("An MBR drive holds at most 4 partitions. Switch to GPT or remove some.");
  }
  if (free() < 0) errs.push(`The partitions are ${sizeText(-free())} larger than the drive can hold.`);
  return errs;
}

function toConfig() {
  return {
    version: 1,
    name: S.name,
    scheme: S.scheme,
    partitions: S.parts.map((p) => ({
      name: p.name,
      size_gb: p.bytes / GB,
      fs: isRaw(p) ? "image" : p.fs,
      bootable: p.bootable,
      immutable: p.immutable,
      // Passwords are deliberately left out: they are never written to disk.
      content: p.content.map((c) => ({ path: c.path, kind: c.kind, extract: c.extract })),
    })),
  };
}

function passwords() {
  const out = {};
  for (const p of S.parts) {
    if (p.bootable && p.boot?.password && p.content[0]) out[p.content[0].path] = p.boot.password;
    for (const c of p.content) if (c.password) out[c.path] = c.password;
  }
  return out;
}

// ---------- content & boot image ----------

async function addContent(p, directory) {
  const picked = await open({ multiple: true, directory, title: directory ? "Add folders" : "Add files or zip archives" });
  if (!picked) return;
  const paths = (Array.isArray(picked) ? picked : [picked]).filter((x) => !p.content.some((c) => c.path === x));
  if (!paths.length) return;
  const info = await invoke("describe_paths", { paths });
  for (const d of info) p.content.push({ path: d.path, kind: d.kind, extract: true, bytes: d.bytes, encrypted: d.encrypted, exists: d.exists, password: "" });
  render();
}

async function describeContent(p) {
  if (!p.content.length) return;
  const info = await invoke("describe_paths", { paths: p.content.map((c) => c.path) });
  info.forEach((d, i) => Object.assign(p.content[i], { bytes: d.bytes, encrypted: d.encrypted, exists: d.exists }));
}

async function chooseBootImage(p) {
  const haveDownloads = S.catalog?.active.some((r) => r.downloaded);
  const picked = await open({ multiple: false, title: "Choose a boot image", defaultPath: haveDownloads ? S.catalog.images_dir : undefined, filters: [{ name: "Boot images", extensions: BOOT_EXTS }] });
  if (!picked) return;
  p.content = [{ path: picked, kind: "file", extract: false, bytes: 0, encrypted: false, exists: true, password: "" }];
  p.boot = null;
  await inspectBoot(p);
}

async function inspectBoot(p, password = "") {
  const path = p.content[0]?.path;
  if (!path) return;
  p.boot = { status: "loading", password };
  render();
  try {
    const info = await invoke("inspect_boot_image", { path, password: password || null });
    if (!p.bootable || p.content[0]?.path !== path) return;
    p.boot = { status: "ok", info, password };
    if (info.mode === "raw") {
      p.fs = "image";
      p.immutable = false;
      p.bytes = ceilMib(info.size_bytes);
      S.parts = [p, ...S.parts.filter((x) => x !== p)];
    } else {
      p.fs = "fat32";
      p.name = cleanName(p.name || info.label || "BOOT", "fat32") || "BOOT";
      p.bytes = Math.max(p.bytes, Math.min(minBytes(p), p.bytes + Math.max(0, free())));
    }
  } catch (e) {
    const msg = errText(e);
    if (msg.includes("PASSWORD_REQUIRED")) p.boot = { status: "password", password: "" };
    else if (msg.includes("PASSWORD_WRONG")) p.boot = { status: "password", password: "", error: "That password did not work" };
    else p.boot = { status: "error", error: msg };
  }
  render();
}

function setBootable(p, on) {
  for (const x of S.parts) {
    if (x.bootable && (x !== p || !on)) {
      // Leaving boot duty: drop the image and return to an ordinary data partition.
      x.bootable = false;
      x.boot = null;
      x.content = [];
      if (x.fs === "image") x.fs = defaultFs();
      x.name = cleanName(x.name, x.fs) || "PART";
    }
  }
  if (on) {
    p.bootable = true;
    p.immutable = false;
    p.fs = "fat32";
    p.name = cleanName(p.name, "fat32");
    const only = p.content.length === 1 ? p.content[0] : null;
    const usable = only && only.kind !== "dir" && BOOT_EXTS.includes(only.path.split(".").pop().toLowerCase());
    p.content = usable ? [only] : [];
    p.boot = null;
    if (usable) inspectBoot(p);
  }
  render();
}

// ---------- drive picker ----------

async function refreshDrives() {
  try {
    S.drives = await invoke("list_drives");
    S.driveError = null;
  } catch (e) {
    S.driveError = errText(e);
  }
  if (S.view === "drives" && S.tab === "build") render();
}

function driveTitle(d) {
  return d.labels.length ? d.labels.join(", ") : "No named volumes";
}

function viewDrives() {
  const list = S.drives.length
    ? S.drives.map((d) =>
        h(
          "button",
          { class: "drive", onclick: () => selectDrive(d) },
          h("div", { class: "glyph" }, "⏏"),
          h("div", { class: "grow" }, h("div", { class: "title" }, driveTitle(d)), h("div", { class: "muted" }, `${d.name || "External drive"} · `, h("span", { class: "mono" }, d.device), d.bus ? ` · ${d.bus}` : "")),
          h("div", { class: "size" }, sizeText(d.size_bytes)),
        ),
      )
    : h("div", { class: "empty" }, S.driveError || "No external drives found. Insert a USB drive; this list refreshes by itself.");
  return h(
    "div",
    { class: "page" },
    h("div", { class: "row" }, h("div", { class: "grow" }, h("h1", null, "Etchy"), h("div", { class: "muted" }, "Choose the USB drive to build. Nothing is written until you confirm at the end.")), h("button", { onclick: refreshDrives }, "Refresh")),
    list,
  );
}

function selectDrive(d) {
  S.drive = d;
  S.view = "editor";
  if (!S.parts.length) S.parts = [newPart(0)];
  // Fit the current layout to this drive.
  if (S.parts.length === 1 && !S.parts[0].bytes) S.parts[0].bytes = capacity();
  render();
}

// ---------- editor ----------

function barEl() {
  const total = S.drive.size_bytes;
  const pct = (b) => `${Math.max(0, (b / total) * 100)}%`;
  const bar = h("div", { class: "bar", id: "bar" });
  const raw = rawBoot();
  if (!raw && overhead() > 0) bar.append(h("div", { class: "seg sys", style: { width: pct(overhead()) }, title: `Reserved for the partition table (${sizeText(overhead())})` }));
  S.parts.forEach((p, i) => {
    const seg = h(
      "div",
      { class: `seg${isRaw(p) ? " locked" : ""}`, style: { width: pct(p.bytes), background: COLORS[(p.uid - 1) % COLORS.length] }, title: `${p.name} · ${sizeText(p.bytes)}` },
      h("div", { class: "n" }, (p.bootable ? "▶ " : "") + (isRaw(p) ? p.boot.info.label || "Boot image" : p.name || "(unnamed)")),
      h("div", { class: "s" }, `${gb(p.bytes)} GB`),
    );
    if (!isRaw(p)) seg.append(h("div", { class: "handle", title: "Drag to resize", onpointerdown: (e) => startDrag(e, i) }));
    bar.append(seg);
  });
  const f = free();
  if (f > 0) {
    bar.append(h("div", { class: "seg free", style: { width: pct(f) }, title: "Unallocated. Double-click to add a partition here.", ondblclick: addPartition }, h("div", { class: "n" }, "Free"), h("div", { class: "s" }, `${gb(f)} GB`)));
  }
  return bar;
}

function startDrag(ev, i) {
  ev.preventDefault();
  const width = document.getElementById("bar").getBoundingClientRect().width;
  const x0 = ev.clientX;
  const a = S.parts[i];
  const next = S.parts[i + 1];
  const b = next && !isRaw(next) ? next : null;
  const a0 = a.bytes;
  const b0 = b?.bytes;
  const f0 = Math.max(0, free());
  const move = (e) => {
    let d = Math.round((((e.clientX - x0) / width) * S.drive.size_bytes) / MIB) * MIB;
    const lo = Math.min(0, minBytes(a) - a0);
    const hi = b ? Math.max(0, b0 - minBytes(b)) : f0;
    d = Math.max(lo, Math.min(hi, d));
    a.bytes = a0 + d;
    if (b) b.bytes = b0 - d;
    refresh();
  };
  const up = () => window.removeEventListener("pointermove", move);
  window.addEventListener("pointermove", move);
  window.addEventListener("pointerup", up, { once: true });
}

function summaryEl() {
  const f = free();
  return h(
    "div",
    { class: "summary", id: "summary" },
    h("span", null, "Drive ", h("b", null, `${gb(S.drive.size_bytes)} GB`)),
    h("span", null, "Allocated ", h("b", null, `${gb(used())} GB`)),
    h("span", { class: f < 0 ? "over" : "" }, f < 0 ? "Over by " : "Free ", h("b", null, `${gb(Math.abs(f))} GB`)),
    h("span", null, "Reserved ", h("b", null, sizeText(overhead()))),
  );
}

function errorsEl(errs) {
  return h("div", { id: "errors" }, errs.length ? h("div", { class: "errors" }, errs.map((e) => h("div", null, e))) : null);
}

/** Cheap update while typing or dragging: no card rebuild, so focus is kept. */
function refresh() {
  if (S.view !== "editor" || S.tab !== "build") return;
  document.getElementById("bar")?.replaceWith(barEl());
  document.getElementById("summary")?.replaceWith(summaryEl());
  const errs = validate();
  document.getElementById("errors")?.replaceWith(errorsEl(errs));
  const go = document.getElementById("go");
  if (go) go.disabled = errs.length > 0;
  for (const p of S.parts) {
    const input = document.querySelector(`[data-size="${p.uid}"]`);
    if (input && input !== document.activeElement) input.value = gb(p.bytes);
  }
}

function contentEl(p) {
  if (p.bootable) {
    const c = p.content[0];
    const b = p.boot;
    let status = null;
    if (b?.status === "loading") status = h("div", { class: "note" }, "Inspecting image… (compressed images are read through once to measure them)");
    else if (b?.status === "error") status = h("div", { class: "note err" }, b.error);
    else if (b?.status === "password") {
      const pw = h("input", { type: "password", placeholder: "Zip password (never saved)", onkeydown: (e) => e.key === "Enter" && inspectBoot(p, pw.value) });
      status = h("div", { class: "item" }, b.error ? h("span", { class: "note err" }, b.error) : h("span", { class: "note" }, "This zip is password protected."), pw, h("button", { class: "small", onclick: () => inspectBoot(p, pw.value) }, "Unlock"));
    } else if (b?.status === "ok") {
      const i = b.info;
      status = h(
        "div",
        { class: "note ok" },
        i.mode === "raw"
          ? `Disk image, ${sizeText(i.size_bytes)}${i.table !== "none" ? ` (${i.table.toUpperCase()})` : ""}. It is written to the start of the drive, so this partition's size and file system come from the image.`
          : `Installer ISO${i.label ? ` "${i.label}"` : ""}, ${sizeText(i.size_bytes)}. Its files are copied onto this FAT32 partition so UEFI firmware can boot it.`,
      );
    }
    return h(
      "div",
      { class: "content" },
      h("div", { class: "item" }, h("span", { class: "tag" }, "boot image"), h("span", { class: "path", title: c?.path }, c ? baseName(c.path) : "No image chosen"), h("button", { class: "small", onclick: () => chooseBootImage(p) }, c ? "Change…" : "Choose image…")),
      status,
      !c && h("div", { class: "note" }, `One file: ${BOOT_EXTS.map((e) => (e === "xz" ? "img.xz" : e)).join(", ")}`),
    );
  }
  const rows = p.content.map((c) => {
    const lockedZip = c.kind === "zip" && c.extract && c.encrypted;
    return h(
      "div",
      { class: `item${c.exists ? "" : " missing"}` },
      h("span", { class: "tag" }, c.kind === "dir" ? "folder" : c.kind),
      h("span", { class: "path", title: c.path }, baseName(c.path)),
      c.exists ? h("span", { class: "muted" }, sizeText(c.bytes)) : h("span", { class: "note err" }, "not found"),
      c.kind === "zip" && h("label", { class: "check", title: "Unpack the archive onto the partition instead of copying the .zip file" }, h("input", { type: "checkbox", checked: c.extract, onchange: (e) => ((c.extract = e.target.checked), describeContent(p).then(render)) }), "extract"),
      lockedZip && h("input", { type: "password", placeholder: "Password (never saved)", value: c.password, oninput: (e) => ((c.password = e.target.value), refresh()) }),
      h("button", { class: "ghost small", title: "Remove", onclick: () => ((p.content = p.content.filter((x) => x !== c)), render()) }, "✕"),
    );
  });
  return h(
    "div",
    { class: "content" },
    rows.length ? rows : h("div", { class: "note" }, "No content: the partition will be created empty."),
    h("div", { class: "row" }, h("button", { class: "small", onclick: () => addContent(p, false) }, "Add files or zip…"), h("button", { class: "small", onclick: () => addContent(p, true) }, "Add folder…")),
  );
}

function cardEl(p) {
  const raw = isRaw(p);
  const f = fsInfo(p.fs);
  const name = h("input", {
    type: "text",
    value: raw ? p.boot.info.label || "Boot image" : p.name,
    disabled: raw,
    maxLength: f?.max_name || 32,
    oninput: (e) => {
      const v = cleanName(e.target.value, p.fs);
      if (v !== e.target.value) e.target.value = v;
      p.name = v;
      refresh();
    },
  });
  const size = h("input", {
    type: "number",
    step: "0.1",
    min: "0",
    value: gb(p.bytes),
    disabled: raw,
    "data-size": p.uid,
    oninput: (e) => {
      const v = parseFloat(e.target.value);
      if (Number.isFinite(v) && v >= 0) {
        p.bytes = floorMib(v * GB);
        refresh();
      }
    },
    onchange: (e) => (e.target.value = gb(p.bytes)),
  });
  const fill = h("button", { class: "small", disabled: raw, title: "Use all unallocated space", onclick: () => ((p.bytes = Math.max(minBytes(p), p.bytes + free())), refresh()) }, "Fill");
  const fsSel = raw
    ? h("select", { disabled: true }, h("option", null, "From boot image"))
    : h(
        "select",
        {
          disabled: p.bootable,
          onchange: (e) => {
            p.fs = e.target.value;
            p.name = cleanName(p.name, p.fs);
            render();
          },
        },
        S.caps.filesystems.map((x) => h("option", { value: x.id, disabled: !x.available, selected: x.id === p.fs }, x.available ? x.label : `${x.label} (${x.note})`)),
      );
  const boot = h("label", { class: "check", title: "Only one partition can be bootable" }, h("input", { type: "radio", name: "bootable", checked: p.bootable, onclick: () => setBootable(p, !p.bootable) }), "Bootable");
  const immutable = h(
    "label",
    { class: `check${p.bootable ? " off" : ""}`, title: p.bootable ? "Not available on the bootable partition" : "Lock the files and flag the partition read-only" },
    h("input", { type: "checkbox", checked: p.immutable, disabled: p.bootable, onchange: (e) => (p.immutable = e.target.checked) }),
    "Immutable",
  );
  return h(
    "div",
    { class: "card", style: { "--c": COLORS[(p.uid - 1) % COLORS.length] } },
    h(
      "div",
      { class: "fields" },
      h("label", { class: "field" }, "Partition name", name),
      h("label", { class: "field" }, "Size (GB)", h("div", { class: "sizebox" }, size, fill)),
      h("label", { class: "field" }, "File system", fsSel),
      boot,
      immutable,
      h("button", { class: "ghost", title: "Remove this partition", onclick: () => ((S.parts = S.parts.filter((x) => x !== p)), render()) }, "✕"),
    ),
    contentEl(p),
  );
}

function viewEditor() {
  const raw = rawBoot();
  const errs = validate();
  const scheme = h(
    "select",
    { disabled: !!raw, title: "Partition table type", onchange: (e) => ((S.scheme = e.target.value), render()) },
    raw
      ? h("option", null, `From image${raw.boot.info.table !== "none" ? ` (${raw.boot.info.table.toUpperCase()})` : ""}`)
      : [h("option", { value: "gpt", selected: S.scheme === "gpt" }, "GPT (recommended)"), h("option", { value: "mbr", selected: S.scheme === "mbr" }, "MBR (legacy)")],
  );
  return [
    h(
      "div",
      { class: "topbar" },
      h("div", { class: "grow" }, h("div", { class: "drive-name" }, driveTitle(S.drive)), h("div", { class: "muted" }, `${S.drive.name || "External drive"} · `, h("span", { class: "mono" }, S.drive.device), ` · ${sizeText(S.drive.size_bytes)}`)),
      h("label", { class: "field" }, "Partition table", scheme),
      h("button", { onclick: () => ((S.view = "drives"), render(), refreshDrives()) }, "Change drive"),
    ),
    h("div", { class: "scroll" }, barEl(), summaryEl(), S.parts.map(cardEl), h("div", null, h("button", { onclick: addPartition }, "+ Add partition")), errorsEl(errs)),
    h(
      "div",
      { class: "footer" },
      h("button", { onclick: loadConfigDialog }, "Load from Config"),
      h("button", { onclick: saveConfigDialog }, "Save this Config"),
      h("div", { class: "grow" }),
      h("button", { class: "danger", id: "go", disabled: errs.length > 0, onclick: confirmBuild }, "ReImage USB"),
    ),
  ];
}

// ---------- configs ----------

async function saveConfigDialog() {
  const name = await modal((close) => {
    const input = h("input", { type: "text", value: S.name || "my-usb", autofocus: true, onkeydown: (e) => e.key === "Enter" && close(input.value) });
    return [
      h("h2", null, "Save this Config"),
      h("div", { class: "muted" }, "Saved to ~/.etchy. Zip passwords are never stored."),
      h("label", { class: "field" }, "Config name", input),
      h("div", { class: "actions" }, h("button", { onclick: () => close(null) }, "Cancel"), h("button", { class: "primary", onclick: () => close(input.value) }, "Save")),
    ];
  });
  if (!name?.trim()) return;
  S.name = name.trim();
  try {
    toast(`Saved to ${await invoke("save_config", { config: toConfig() })}`);
  } catch (e) {
    toast(errText(e));
  }
}

async function loadConfigDialog() {
  let list = [];
  try {
    list = await invoke("list_configs");
  } catch (e) {
    return toast(errText(e));
  }
  const file = await modal((close) => [
    h("h2", null, "Load from Config"),
    list.length
      ? list.map((c) => h("button", { class: "cfg", onclick: () => close(c.file) }, h("b", { class: "grow" }, c.name), h("span", { class: "muted" }, `${c.partitions} partition${c.partitions === 1 ? "" : "s"} · ${new Date(c.modified * 1000).toLocaleString()}`)))
      : h("div", { class: "empty" }, "No saved configs in ~/.etchy yet."),
    h("div", { class: "actions" }, h("button", { onclick: () => close(null) }, "Cancel")),
  ]);
  if (!file) return;
  try {
    await applyConfig(await invoke("load_config", { file }));
    toast("Config loaded. Re-enter any zip passwords.");
  } catch (e) {
    toast(errText(e));
  }
}

async function applyConfig(cfg) {
  S.name = cfg.name || "";
  S.scheme = cfg.scheme || "gpt";
  S.parts = (cfg.partitions || []).map((pc) => ({
    uid: nextUid++,
    name: pc.name,
    bytes: floorMib(Math.round(pc.size_gb * GB)),
    fs: pc.fs === "image" ? "fat32" : pc.fs,
    bootable: !!pc.bootable,
    immutable: !!pc.immutable && !pc.bootable,
    content: (pc.content || []).map((c) => ({ path: c.path, kind: c.kind, extract: c.extract !== false, bytes: 0, encrypted: false, exists: true, password: "" })),
    boot: null,
  }));
  render();
  await Promise.all(S.parts.filter((p) => !p.bootable).map(describeContent));
  render();
  const boot = S.parts.find((p) => p.bootable && p.content.length);
  if (boot) await inspectBoot(boot);
}

// ---------- build ----------

async function confirmBuild() {
  if (validate().length) return;
  const label = `${driveTitle(S.drive)} (${S.drive.device}, ${sizeText(S.drive.size_bytes)})`;
  const ok = await modal((close) => [
    h("div", { class: "big" }, "This will wipe the USB drive, all data will be lost"),
    h("div", { class: "muted" }, label),
    h("div", { class: "actions" }, h("button", { autofocus: true, onclick: () => close(false) }, "Er, Wait... Cancel"), h("button", { class: "danger", onclick: () => close(true) }, `I understand, destroy all data on my USB: ${driveTitle(S.drive)}`)),
  ]);
  if (ok) runBuild();
}

async function runBuild() {
  S.build = { step: "Starting…", index: 0, total: 1, label: "", done: 0, of: 0, log: [], result: null, error: null };
  S.view = "build";
  render();
  const off = await listen("build-event", ({ payload: e }) => {
    const b = S.build;
    if (e.kind === "step") Object.assign(b, { step: e.label, index: e.index, total: e.total, label: "", done: 0, of: 0 }), b.log.push(`▸ ${e.label}`);
    else if (e.kind === "progress") Object.assign(b, { label: e.label, done: e.done, of: e.total });
    else if (e.kind === "log") b.log.push(e.message);
    if (S.tab === "build") render();
  });
  try {
    S.build.result = await invoke("start_build", {
      request: { device: S.drive.id, expected_size: S.drive.size_bytes, confirm: S.drive.id, config: toConfig(), passwords: passwords() },
    });
  } catch (e) {
    S.build.error = errText(e);
  }
  off();
  render();
}

function viewBuild() {
  const b = S.build;
  const finished = b.result || b.error;
  const frac = b.of > 0 ? Math.min(1, b.done / b.of) : 0;
  const overall = finished ? 1 : Math.min(1, (Math.max(0, b.index - 1) + frac) / b.total);
  const log = h("div", { class: "log mono" }, b.log.map((l) => h("div", null, l)));
  queueMicrotask(() => (log.scrollTop = log.scrollHeight));
  const body = [h("h1", null, b.error ? "Build failed" : b.result ? "Your USB drive is ready" : `Building ${driveTitle(S.drive)}`)];
  if (!finished) {
    body.push(
      h("div", null, h("b", null, `Step ${b.index} of ${b.total}: `), b.step),
      h("div", { class: "progress" }, h("div", { style: { width: `${overall * 100}%` } })),
      h("div", { class: "muted" }, b.of > 0 ? `${b.label}: ${sizeText(b.done)} of ${sizeText(b.of)}` : "Working…"),
      h("div", { class: "muted" }, "Do not unplug the drive. macOS may ask for your password to write to it."),
    );
  }
  if (b.error) body.push(h("div", { class: "banner err" }, h("b", null, "Error: "), b.error), h("div", { class: "muted" }, "If the build had already started writing, the drive may be left partly built. Fix the problem and run it again."));
  if (b.result) {
    body.push(h("div", { class: "banner ok" }, b.result.mounts.length ? ["Partitions are open in the file manager: ", h("b", null, b.result.mounts.map(baseName).join(", "))] : "The boot image was written."));
    for (const w of b.result.warnings) body.push(h("div", { class: "banner warn" }, w));
  }
  body.push(log);
  if (finished) {
    body.push(
      h(
        "div",
        { class: "row" },
        h("button", { onclick: () => ((S.view = "editor"), render()) }, "Back to layout"),
        b.result?.mounts.length ? h("button", { onclick: () => invoke("reveal_paths", { paths: b.result.mounts }) }, "Show partitions") : null,
        h("div", { class: "grow" }),
        b.result ? h("button", { class: "primary", onclick: ejectDrive }, "Eject drive") : null,
      ),
    );
  }
  return h("div", { class: "page" }, body);
}

async function ejectDrive() {
  try {
    await invoke("eject_drive", { device: S.drive.id });
    toast("Drive ejected. It is safe to unplug.");
    S.drive = null;
    S.view = "drives";
    render();
    refreshDrives();
  } catch (e) {
    toast(errText(e));
  }
}

// ---------- find image ----------

const TRASH = '<svg viewBox="0 0 24 24" width="16" height="16" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M3 6h18"/><path d="M8 6V4a1 1 0 0 1 1-1h6a1 1 0 0 1 1 1v2"/><path d="M19 6l-1 14a1 1 0 0 1-1 1H7a1 1 0 0 1-1-1L5 6"/><path d="M10 11v6M14 11v6"/></svg>';

async function loadCatalog() {
  try {
    S.catalog = await invoke("catalog_get");
    S.catalogError = null;
  } catch (e) {
    S.catalogError = errText(e);
  }
  if (S.tab === "find") render();
}

async function startDownload(r) {
  S.dl = { id: r.id, done: 0, total: 0 };
  S.dlError = null;
  render();
  try {
    const d = await invoke("download_image", { id: r.id });
    toast(d.verified ? `${r.file} downloaded and checksum verified` : `${r.file} downloaded (no checksum to verify against)`);
  } catch (e) {
    S.dlError = { id: r.id, msg: errText(e) };
  }
  S.dl = null;
  await loadCatalog();
}

function imageCell(r) {
  if (!r.image_url) return h("span", { class: "muted" }, "No download: follow the link to browse images");
  const out = [h("div", { class: "mono file", title: r.image_url }, r.file || r.image_url)];
  const dl = S.dl?.id === r.id ? S.dl : null;
  if (r.problems.length) {
    out.push(h("div", { class: "note err" }, r.problems.join("; ")));
  } else if (dl) {
    const pct = dl.total > 0 ? Math.min(100, (dl.done / dl.total) * 100) : 0;
    out.push(
      h("div", { class: "progress" }, h("div", { style: { width: `${pct}%` } })),
      h("div", { class: "row" }, h("span", { class: "note grow" }, dl.total > 0 ? `${sizeText(dl.done)} of ${sizeText(dl.total)}` : `${sizeText(dl.done)} so far`), h("button", { class: "small", onclick: () => invoke("cancel_download") }, "Cancel")),
    );
  } else if (r.downloaded) {
    out.push(
      h(
        "div",
        { class: "row wrap" },
        h("span", { class: `note grow ${r.verified ? "ok" : ""}` }, `Downloaded, ${sizeText(r.bytes)}, ${r.verified ? "checksum verified" : "not verified"}`),
        h("button", { class: "small", onclick: () => invoke("reveal_paths", { paths: [S.catalog.images_dir] }) }, "Show folder"),
        h("button", { class: "small", disabled: !!S.dl, onclick: () => startDownload(r) }, "Download again"),
      ),
    );
  } else {
    out.push(h("div", { class: "row" }, h("button", { class: "small primary", disabled: !!S.dl, onclick: () => startDownload(r) }, "Download"), h("span", { class: "note" }, r.checksum ? "Verified against its SHA-256 after download" : "No checksum on this row: cannot be verified")));
  }
  if (S.dlError?.id === r.id) out.push(h("div", { class: "note err" }, S.dlError.msg));
  return out;
}

function viewFind() {
  const c = S.catalog;
  let body;
  if (!c) {
    body = S.catalogError ? h("div", { class: "banner err" }, S.catalogError) : h("div", { class: "muted" }, "Loading…");
  } else {
    const link = (r) => h("button", { class: "link", title: r.info_url, onclick: () => invoke("open_url", { url: r.info_url }).catch((e) => toast(errText(e))) }, r.name);
    const rows = c.active.map((r) =>
      h(
        "tr",
        null,
        h("td", { class: "name" }, link(r)),
        h("td", null, imageCell(r)),
        h(
          "td",
          { class: "act" },
          h("button", {
            class: "ghost icon",
            title: "Remove this row (it can be restored below)",
            disabled: S.dl?.id === r.id,
            innerHTML: TRASH,
            onclick: async () => {
              await invoke("catalog_remove", { id: r.id }).catch((e) => toast(errText(e)));
              S.showRemoved = true;
              loadCatalog();
            },
          }),
        ),
      ),
    );
    const removed = c.deleted.length
      ? h(
          "div",
          { class: "removed" },
          h("button", { class: "ghost small", onclick: () => ((S.showRemoved = !S.showRemoved), render()) }, `${S.showRemoved ? "▾" : "▸"} Removed (${c.deleted.length})`),
          S.showRemoved &&
            c.deleted.map((r) =>
              h(
                "div",
                { class: "item" },
                h("span", { class: "path", title: r.image_url || r.info_url }, r.name),
                h("button", { class: "small", onclick: () => invoke("catalog_restore", { id: r.id }).then(loadCatalog, (e) => toast(errText(e))) }, "Restore"),
              ),
            ),
        )
      : null;
    body = [
      h(
        "table",
        { class: "tbl" },
        h("thead", null, h("tr", null, h("th", null, "Name"), h("th", null, "Image"), h("th", null))),
        h("tbody", null, rows.length ? rows : h("tr", null, h("td", { colSpan: 3, class: "muted" }, "No images listed yet. Add one below."))),
      ),
      h("div", { class: "row" }, h("button", { class: "primary", onclick: addImageDialog }, "Add"), h("button", { onclick: loadCatalog }, "Refresh"), h("span", { class: "note" }, "Saved in ", h("span", { class: "mono" }, "~/.etchy/etchy.json"), ". Images download to ", h("span", { class: "mono" }, "~/.etchy/images"), ".")),
      removed,
    ];
  }
  return h("div", { class: "scroll" }, h("div", { class: "page wide" }, h("div", null, h("h1", null, "Find Image"), h("div", { class: "muted" }, "Click a name to read about the image. Download fetches it and checks its SHA-256 before it can be used as a boot image.")), body));
}

async function addImageDialog() {
  const added = await modal((close) => {
    const field = (label, placeholder, auto) => {
      const input = h("input", { type: "text", placeholder, autofocus: auto, spellcheck: false, onkeydown: (e) => e.key === "Enter" && submit() });
      return [h("label", { class: "field" }, label, input), input];
    };
    const [nameL, name] = field("Name (Site:Image)", "Github:Talos1.14.8", true);
    const [infoL, info] = field("Information link", "https://github.com/siderolabs/talos/releases");
    const [imageL, image] = field("Image download link (leave empty for a link-only row)", "https://…/metal-amd64.iso");
    const [sumL, sum] = field("SHA-256, or link to a checksum file (recommended)", "https://…/sha256sum.txt");
    const msg = h("div");
    const btn = h("button", { class: "primary", onclick: () => submit() }, "Add");
    let acceptedKey = null;
    const say = (cls, lines) => msg.replaceChildren(...(lines.length ? [h("div", { class: `banner ${cls}` }, lines.map((l) => h("div", null, l)))] : []));
    const reset = (label) => ((btn.disabled = false), (btn.textContent = label));
    async function submit() {
      if (btn.disabled) return;
      const entry = { id: "", name: name.value.trim(), info_url: info.value.trim(), image_url: image.value.trim(), checksum: sum.value.trim() };
      const key = JSON.stringify(entry);
      btn.disabled = true;
      try {
        if (key !== acceptedKey) {
          btn.textContent = "Checking links…";
          say("", []);
          const res = await invoke("catalog_check", { entry });
          if (res.errors.length) {
            say("err", res.errors);
            return reset("Add");
          }
          if (res.warnings.length) {
            acceptedKey = key;
            say("warn", res.warnings);
            return reset("Add anyway");
          }
        }
        await invoke("catalog_add", { entry });
        close(true);
      } catch (e) {
        say("err", [errText(e)]);
        reset("Add");
      }
    }
    return [h("h2", null, "Add an image"), nameL, infoL, imageL, sumL, msg, h("div", { class: "actions" }, h("button", { onclick: () => close(false) }, "Cancel"), btn)];
  });
  if (added) {
    toast("Row added");
    loadCatalog();
  }
}

// ---------- about ----------

function viewAbout() {
  return h(
    "div",
    { class: "scroll" },
    h("div", { class: "page wide" }, h("div", null, h("h1", null, "About Etchy"), h("div", { class: "muted" }, "Where Etchy keeps its files and how to edit them safely. The same text is saved at ", h("span", { class: "mono" }, "~/.etchy/AGENTS.md"), " for AI assistants to read.")), h("pre", { class: "about" }, S.about || "Loading…")),
  );
}

// ---------- root ----------

function tabsEl() {
  const tab = (id, label) =>
    h(
      "button",
      {
        class: `tab${S.tab === id ? " on" : ""}`,
        onclick: () => {
          S.tab = id;
          render();
          if (id === "find") loadCatalog();
          if (id === "build" && S.view === "drives") refreshDrives();
        },
      },
      label,
    );
  return h("div", { class: "tabs" }, tab("build", "Build USB"), tab("find", "Find Image"), tab("about", "About"));
}

function render() {
  clearInterval(driveTimer);
  const tabs = tabsEl();
  if (S.tab === "find") return app.replaceChildren(tabs, viewFind());
  if (S.tab === "about") return app.replaceChildren(tabs, viewAbout());
  if (S.view === "drives") {
    app.replaceChildren(tabs, viewDrives());
    driveTimer = setInterval(refreshDrives, 3000);
  } else if (S.view === "editor") {
    const scroller = app.querySelector(".scroll");
    const top = scroller?.scrollTop || 0;
    app.replaceChildren(tabs, ...viewEditor());
    const again = app.querySelector(".scroll");
    if (again) again.scrollTop = top;
  } else {
    app.replaceChildren(tabs, viewBuild());
  }
}

async function start() {
  try {
    S.caps = await invoke("host_caps");
  } catch (e) {
    app.replaceChildren(h("div", { class: "page" }, h("h1", null, "Etchy"), h("div", { class: "banner err" }, errText(e))));
    return;
  }
  if (!S.caps.filesystems.some((f) => f.available)) {
    app.replaceChildren(h("div", { class: "page" }, h("h1", null, "Etchy"), h("div", { class: "banner err" }, `Etchy cannot build drives on this operating system (${S.caps.os}) yet.`)));
    return;
  }
  listen("download-event", ({ payload: p }) => {
    if (S.dl?.id !== p.id) return;
    Object.assign(S.dl, { done: p.done, total: p.total });
    if (S.tab === "find") render();
  });
  invoke("about_text").then((t) => (S.about = t));
  render();
  refreshDrives();
  loadCatalog();
}

start();
