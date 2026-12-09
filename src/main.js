const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const $ = (sel, root = document) => root.querySelector(sel);
const esc = (s) => String(s ?? "").replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c]);
const fmtSize = (b) => {
  if (b < 1024) return `${b} B`;
  const u = ["KB", "MB", "GB", "TB"];
  let i = -1;
  do { b /= 1024; i++; } while (b >= 1024 && i < u.length - 1);
  return `${b.toFixed(b < 10 ? 1 : 0)} ${u[i]}`;
};
const fmtNum = (n) => n.toLocaleString("th-TH");
const serverLabel = (s) => `${s.conn.host}:${s.conn.port}`;

/** Every server shown, keyed by host:port. */
let servers = [];
let lastInstalls = [];

// ======================= scan =======================

async function scan() {
  const btn = $("#btn-scan");
  btn.disabled = true;
  $("#servers").innerHTML = `<div class="empty"><span class="spinner"></span>กำลังสแกนหาฐานข้อมูลในเครื่อง…</div>`;
  try {
    const r = await invoke("scan_servers");
    lastInstalls = r.installs;
    // Keep servers that were connected by hand and aren't in this scan.
    const manual = servers.filter((s) => s.manual && !r.servers.some((x) => serverLabel(x) === serverLabel(s)));
    servers = [...r.servers, ...manual];
    render();
  } catch (e) {
    $("#servers").innerHTML = `<div class="empty error">${esc(e)}</div>`;
  } finally {
    btn.disabled = false;
  }
}

function render() {
  const inst = $("#installs");
  inst.innerHTML = lastInstalls
    .map(
      (i) => `<span class="chip" title="${esc(i.path)}"><span class="dot ${i.running ? "on" : ""}"></span>
        ${esc(i.name)} · พอร์ต ${i.port} · ${i.running ? "กำลังทำงาน" : "ไม่ได้เปิด"}</span>`,
    )
    .join("");
  const stopped = lastInstalls.filter((i) => !i.running);
  if (stopped.length) {
    inst.innerHTML += `<div class="hint">พบ ${esc(stopped.map((i) => i.name).join(", "))} แต่ MySQL ยังไม่ได้เปิด —
      เปิด MySQL ใน Control Panel (เช่น XAMPP → Manage Servers → MySQL Database → Start) แล้วกด “สแกนใหม่”</div>`;
  }

  const box = $("#servers");
  if (!servers.length) {
    box.innerHTML = `<div class="empty">ไม่พบเซิร์ฟเวอร์ MySQL / MariaDB ที่เปิดอยู่<br/>
      <span class="small">ลองเปิด XAMPP / MAMP / Laragon หรือกด “+ เชื่อมต่อเอง”</span></div>`;
    return;
  }
  box.innerHTML = servers.map(renderServer).join("");
}

function renderServer(s, idx) {
  const kind = s.version ? (/mariadb/i.test(s.version) ? "MariaDB" : "MySQL") : "";
  const head = `<div class="server-head">
      <div>
        <span class="title">${esc(s.source || "MySQL server")}</span>
        ${kind ? `<span class="badge">${kind} ${esc(s.version.split("-")[0])}</span>` : ""}
        <div class="muted small">${esc(serverLabel(s))} · ผู้ใช้ ${esc(s.conn.user)}</div>
      </div>
      <button class="ghost small" data-refresh="${idx}">รีเฟรช</button>
    </div>`;

  if (s.status !== "ok") {
    const msg = s.status === "auth_required" ? "ต้องใช้รหัสผ่าน" : "เชื่อมต่อไม่ได้";
    return `<div class="server">${head}
      <form class="server-auth" data-auth="${idx}">
        <div class="small error">${msg}: ${esc(s.error || "")}</div>
        <div class="grid2" style="max-width:420px">
          <label>User<input name="user" value="${esc(s.conn.user)}" /></label>
          <label>Password<input name="password" type="password" autocomplete="off" /></label>
        </div>
        <button class="primary small" style="margin-top:10px">เชื่อมต่อ</button>
      </form></div>`;
  }

  const rows = s.databases.length
    ? s.databases
        .map(
          (d) => `<tr>
          <td><strong>${esc(d.name)}</strong></td>
          <td class="num">${fmtNum(d.tables)}</td>
          <td class="num">${fmtSize(d.size_bytes)}</td>
          <td class="act"><button class="small primary" data-clone="${idx}" data-db="${esc(d.name)}">โคลน</button></td>
        </tr>`,
        )
        .join("")
    : `<tr><td colspan="4" class="muted">ยังไม่มีฐานข้อมูล</td></tr>`;
  return `<div class="server">${head}
    <table>
      <thead><tr><th>ฐานข้อมูล</th><th class="num">ตาราง</th><th class="num">ขนาด</th><th></th></tr></thead>
      <tbody>${rows}</tbody>
    </table></div>`;
}

async function reconnect(idx, conn) {
  const s = servers[idx];
  const info = await invoke("connect_server", { conn });
  servers[idx] = { ...info, source: s.source, manual: s.manual };
  render();
  return servers[idx];
}

$("#servers").addEventListener("click", (e) => {
  const t = e.target.closest("button");
  if (!t) return;
  if (t.dataset.refresh !== undefined) {
    const i = +t.dataset.refresh;
    t.disabled = true;
    reconnect(i, servers[i].conn).catch(alert);
  } else if (t.dataset.clone !== undefined) {
    openClone(servers[+t.dataset.clone], t.dataset.db);
  }
});

$("#servers").addEventListener("submit", (e) => {
  e.preventDefault();
  const i = +e.target.dataset.auth;
  const f = new FormData(e.target);
  reconnect(i, { ...servers[i].conn, user: f.get("user"), password: f.get("password") }).catch(alert);
});

$("#btn-scan").addEventListener("click", scan);

// ======================= manual connection =======================

const dlgManual = $("#dlg-manual");
$("#btn-manual").addEventListener("click", () => {
  $("#manual-error").hidden = true;
  dlgManual.showModal();
});
$("#form-manual").addEventListener("submit", async (e) => {
  e.preventDefault();
  const f = new FormData(e.target);
  const conn = { host: f.get("host"), port: +f.get("port"), user: f.get("user"), password: f.get("password") };
  const info = await invoke("connect_server", { conn });
  if (info.status !== "ok") {
    $("#manual-error").textContent = info.error;
    $("#manual-error").hidden = false;
    return;
  }
  info.manual = true;
  servers = servers.filter((s) => serverLabel(s) !== serverLabel(info));
  servers.push(info);
  render();
  dlgManual.close();
});
document.querySelectorAll("[data-close]").forEach((b) => b.addEventListener("click", () => b.closest("dialog").close()));

// ======================= clone =======================

const dlgClone = $("#dlg-clone");
const formClone = $("#form-clone");
let cloneSource = null;
let cloning = false;

function setMode(mode) {
  formClone.querySelectorAll("[data-mode]").forEach((el) => {
    el.hidden = !el.dataset.mode.split(" ").includes(mode);
  });
  formClone.newName.required = mode !== "file";
}

function setCloneUi(state) {
  // state: "form" | "running" | "done"
  const running = state === "running";
  formClone.querySelectorAll("input, select, #btn-browse").forEach((el) => (el.disabled = running || state === "done"));
  $("#btn-clone-start").hidden = state !== "form";
  $("#btn-clone-cancel").textContent = running ? "หยุด" : state === "done" ? "ปิด" : "ยกเลิก";
  $("#clone-progress").hidden = state === "form";
}

function openClone(server, db) {
  cloneSource = { server, db };
  formClone.reset();
  $("#clone-db").textContent = db;
  $("#clone-source").textContent = `จาก ${server.source || "MySQL"} · ${serverLabel(server)}`;
  formClone.newName.value = `${db}_copy`;

  const pick = $("#clone-pick-server");
  const others = servers.filter((s) => s.status === "ok");
  pick.innerHTML =
    `<option value="">— กรอกเอง —</option>` +
    others.map((s, i) => `<option value="${i}">${esc(s.source || "MySQL")} · ${esc(serverLabel(s))}</option>`).join("");
  pick.onchange = () => {
    const s = others[+pick.value];
    if (!s) return;
    formClone.host.value = s.conn.host;
    formClone.port.value = s.conn.port;
    formClone.user.value = s.conn.user;
    formClone.password.value = s.conn.password;
  };

  setMode("same");
  setCloneUi("form");
  $("#clone-result").hidden = true;
  $("#clone-error").hidden = true;
  dlgClone.showModal();
}

$("#clone-mode").addEventListener("change", (e) => setMode(e.target.value));

$("#btn-browse").addEventListener("click", async () => {
  const p = await invoke("pick_sql_file", { suggested: cloneSource.db });
  if (p) formClone.path.value = p;
});

$("#btn-clone-cancel").addEventListener("click", () => {
  if (cloning) invoke("cancel_clone");
  else dlgClone.close();
});
dlgClone.addEventListener("cancel", (e) => {
  if (cloning) e.preventDefault(); // Esc must not hide a running job
});

formClone.addEventListener("submit", async (e) => {
  e.preventDefault();
  const f = new FormData(formClone);
  const mode = f.get("mode");
  const { server, db } = cloneSource;
  let target;
  if (mode === "file") {
    if (!f.get("path")) {
      $("#btn-browse").click();
      return;
    }
    target = { kind: "file", path: f.get("path") };
  } else {
    const conn =
      mode === "same"
        ? server.conn
        : { host: f.get("host"), port: +f.get("port"), user: f.get("user"), password: f.get("password") };
    target = { kind: "server", conn, database: f.get("newName").trim(), overwrite: f.get("overwrite") === "on" };
  }

  $("#clone-error").hidden = true;
  $("#clone-result").hidden = true;
  $("#clone-status").textContent = "กำลังเริ่ม…";
  $("#clone-progress .bar").classList.add("indeterminate");
  setCloneUi("running");
  cloning = true;
  try {
    const s = await invoke("start_clone", { request: { source: server.conn, database: db, target } });
    const where = target.kind === "file" ? target.path : `${target.database} (${target.conn.host}:${target.conn.port})`;
    $("#clone-progress .bar").classList.remove("indeterminate");
    $("#clone-progress .bar > div").style.width = "100%";
    $("#clone-status").textContent = "";
    $("#clone-result").innerHTML = `<div class="result">
      <strong>โคลนเสร็จใน ${s.seconds.toFixed(1)} วินาที</strong>
      <div class="small">${s.tables} ตาราง · ${fmtNum(s.rows)} แถว · ${s.views} view · ${s.triggers} trigger · ${s.routines} procedure/function</div>
      <div class="small muted">ไปที่: ${esc(where)}</div>
      ${s.warnings.length ? `<ul>${s.warnings.map((w) => `<li>${esc(w)}</li>`).join("")}</ul>` : ""}
    </div>`;
    $("#clone-result").hidden = false;
    setCloneUi("done");
    // Show the new database in the list.
    if (target.kind === "server") {
      const i = servers.findIndex((x) => serverLabel(x) === `${target.conn.host}:${target.conn.port}`);
      if (i >= 0) reconnect(i, servers[i].conn).catch(() => {});
    }
  } catch (err) {
    $("#clone-error").textContent = String(err);
    $("#clone-error").hidden = false;
    setCloneUi("form");
  } finally {
    cloning = false;
  }
});

const PHASE = { table: "ตาราง", view: "view", trigger: "trigger" };
listen("clone-progress", ({ payload: p }) => {
  const bar = $("#clone-progress .bar");
  if (p.phase === "table" && p.total) {
    bar.classList.remove("indeterminate");
    $("#clone-progress .bar > div").style.width = `${Math.round((p.done / p.total) * 100)}%`;
    $("#clone-status").textContent = `ตาราง ${p.done + 1}/${p.total}: ${p.object} · คัดลอกแล้ว ${fmtNum(p.rows)} แถว`;
  } else if (p.phase !== "done") {
    $("#clone-status").textContent = `กำลังสร้าง ${PHASE[p.phase] || p.phase}: ${p.object ?? ""}`;
  }
});

// ======================= updates =======================
// Same idea as Sparkle in Petal: check GitHub Releases on launch and every
// 24 h; the download is verified against the public key built into the app.

const banner = $("#update-banner");
const DAY = 24 * 60 * 60 * 1000;

async function checkUpdate({ silent }) {
  const btn = $("#btn-check-update");
  btn.disabled = true;
  btn.textContent = "กำลังตรวจ…";
  try {
    const u = await invoke("check_update");
    if (u) {
      if (silent && localStorage.getItem("skipVersion") === u.version) return;
      $("#update-title").textContent = `มีเวอร์ชันใหม่ ${u.version} (ตอนนี้ ${u.current})`;
      $("#update-notes").textContent = u.notes || "";
      $("#update-bar").hidden = true;
      $("#btn-update-install").disabled = false;
      $("#btn-update-later").disabled = false;
      banner.dataset.version = u.version;
      banner.hidden = false;
    } else if (!silent) {
      alert("คุณใช้เวอร์ชันล่าสุดอยู่แล้ว");
    }
  } catch (e) {
    if (!silent) alert(`ตรวจหาอัปเดตไม่สำเร็จ: ${e}`);
  } finally {
    btn.disabled = false;
    btn.textContent = "ตรวจหาอัปเดต";
  }
}

$("#btn-check-update").addEventListener("click", () => checkUpdate({ silent: false }));
$("#btn-update-later").addEventListener("click", () => {
  localStorage.setItem("skipVersion", banner.dataset.version);
  banner.hidden = true;
});
$("#btn-update-install").addEventListener("click", async () => {
  $("#btn-update-install").disabled = true;
  $("#btn-update-later").disabled = true;
  $("#update-bar").hidden = false;
  $("#update-notes").textContent = "กำลังดาวน์โหลด…";
  try {
    await invoke("install_update"); // restarts the app when done
  } catch (e) {
    $("#update-notes").textContent = `ติดตั้งไม่สำเร็จ: ${e}`;
    $("#btn-update-later").disabled = false;
  }
});
listen("update-progress", ({ payload: p }) => {
  const pct = p.total ? Math.round((p.downloaded / p.total) * 100) : 0;
  $("#update-bar > div").style.width = `${pct}%`;
  $("#update-notes").textContent = p.total
    ? `กำลังดาวน์โหลด ${fmtSize(p.downloaded)} / ${fmtSize(p.total)}`
    : `กำลังดาวน์โหลด ${fmtSize(p.downloaded)}`;
});

// ======================= start =======================

invoke("app_version").then((v) => ($("#version").textContent = `v${v}`));
scan();
setTimeout(() => checkUpdate({ silent: true }), 3000);
setInterval(() => checkUpdate({ silent: true }), DAY);
