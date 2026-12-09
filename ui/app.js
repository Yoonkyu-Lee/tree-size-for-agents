"use strict";

const token = location.hash.slice(1);
if (location.hash) history.replaceState(null, "", location.pathname + location.search);

const $ = (id) => document.getElementById(id);
const state = {
  view: "evidence", entries: new Map(), lastEntry: null, selected: null,
  drives: [], statuses: new Map(), online: false, evidenceRequest: 0,
  tree: null, treeRequest: 0, expanded: new Map(), inspect: null, inspectRequest: 0,
  recommendation: null, recommendationRequest: 0,
  change: null, changeRequest: 0,
  defaultPathSet: false,
  summaries: [], summarizing: false,
};
const phaseNames = { idle: "대기", scanning: "스캔 중", building: "스냅샷 구성 중", done: "완료", failed: "실패" };
const recommendations = {
  cleanup_safe: "안전한 정리", cleanup_after_review: "확인 후 정리", cleanup: "정리",
  move: "이동", archive_copy: "보관 복사", review: "검토", keep_on_ssd: "SSD 유지",
};
const clock = new Intl.DateTimeFormat("ko-KR", { dateStyle: "short", timeStyle: "medium" });
const numbers = new Intl.NumberFormat("ko-KR");
const items = (value) => Array.isArray(value) ? value : [];
const isRecord = (value) => value !== null && typeof value === "object" && !Array.isArray(value);

function element(tag, className, ...children) {
  const node = document.createElement(tag);
  if (className) node.className = className;
  for (const child of children) {
    if (child === null || child === undefined) continue;
    node.append(child instanceof Node ? child : String(child));
  }
  return node;
}

function button(name, action, className) {
  const node = element("button", className, name);
  node.type = "button";
  node.addEventListener("click", action);
  return node;
}

function tag(text, kind = "") { return element("span", ["tag", kind].filter(Boolean).join(" "), text); }
function time(value) {
  if (value == null || value === 0) return "—";
  const date = new Date(typeof value === "number" ? value * 1000 : value);
  return Number.isNaN(date.getTime()) ? String(value) : clock.format(date);
}
function size(bytes) {
  if (!Number.isFinite(bytes)) return "—";
  const sign = bytes < 0 ? "-" : "";
  const units = ["B", "KB", "MB", "GB", "TB", "PB", "EB"];
  let i = 0;
  let amount = Math.abs(bytes);
  while (amount >= 1024 && i < units.length - 1) { amount /= 1024; i++; }
  return sign + (i ? amount.toFixed(1) : Math.round(amount)) + " " + units[i];
}
function amount(row, key) { return row?.[key + "_h"] ?? size(row?.[key]); }
function age(seconds) {
  if (!Number.isFinite(seconds)) return "—";
  if (seconds < 60) return `${seconds}초 전`;
  if (seconds < 3600) return `${Math.floor(seconds / 60)}분 전`;
  if (seconds < 86400) return `${Math.floor(seconds / 3600)}시간 전`;
  return `${Math.floor(seconds / 86400)}일 전`;
}
function display(value) {
  if (value == null) return "—";
  if (typeof value === "boolean") return value ? "예" : "아니요";
  if (isRecord(value) || Array.isArray(value)) return JSON.stringify(value);
  return String(value);
}
function fields(pairs) {
  const list = element("dl", "field-grid");
  for (const [name, value] of pairs) {
    if (value === undefined) continue;
    const field = element("div", "", element("dt", "", name), element("dd", "", value instanceof Node ? value : display(value)));
    list.append(field);
  }
  return list;
}

function jsonDetails(title, value) {
  return element("details", "", element("summary", "", title), element("pre", "", JSON.stringify(value, null, 2)));
}

function table(headers, rows, rowIds = []) {
  const headings = element("tr");
  for (const header of headers) headings.append(element("th", "", header));
  const body = element("tbody");
  for (const [index, cells] of rows.entries()) {
    const row = element("tr");
    if (rowIds[index] != null) row.dataset.itemId = rowIds[index];
    for (const cell of cells) row.append(element("td", "", cell));
    body.append(row);
  }
  return element("div", "table-wrap", element("table", "", element("thead", "", headings), body));
}

function commandText(args) {
  return ["tsa", ...items(args).map((arg) => /[\s"]/.test(String(arg)) ? JSON.stringify(arg) : arg)].join(" ");
}
function getVolume(path) { return /^[a-z]:/i.exec(path ?? "")?.[0].toUpperCase() ?? null; }
function guidKey(guid) { return String(guid ?? "").toLowerCase().replace(/[\\/]+$/, ""); }

async function api(path, query = []) {
  if (!token) throw new Error("tsa serve가 출력한 토큰 포함 주소를 열어 주세요.");
  const url = new URL(path, location.origin);
  for (const [key, value] of query) url.searchParams.append(key, String(value));
  const response = await fetch(url, { headers: { Authorization: `Bearer ${token}` }, cache: "no-store" });
  if (response.status === 401 || response.status === 403) throw new Error("서버 인증이 필요합니다. tsa serve에서 새 주소를 열어 주세요.");
  const body = await response.json();
  if (!response.ok || body.ok === false) {
    const error = body.error ?? {};
    const problem = new Error([error.code, error.message, error.hint].filter(Boolean).join(" · ") || `요청 실패 (${response.status})`);
    problem.code = error.code;
    problem.hint = error.hint;
    throw problem;
  }
  return body;
}
const run = (args) => api("/api/run", args.map((arg) => ["arg", arg]));
const nextCursor = (answer) => answer?.page ? answer.page.next_cursor : answer?.next_cursor;
const sourceVolume = (answer) => answer?.snapshot?.volume ?? getVolume(answer?.data?.path) ?? answer?.data?.volume;

function updatePage(answer, next) {
  if (next.page) answer.page = next.page;
  else answer.next_cursor = next.next_cursor;
  answer.rest = next.rest;
}

function snapshotLine(snapshot) {
  if (!snapshot) return "게시된 스냅샷 없음";
  const parts = [time(snapshot.observed_at), age(snapshot.age_s)];
  const term = (label, detail) => {
    const node = element("span", "", label);
    node.title = detail;
    return node;
  };
  if (snapshot.stale) parts.push("오래된 스냅샷");
  if (snapshot.refreshing) parts.push("새 스냅샷 준비 중");
  if (snapshot.incomplete && snapshot.gaps?.count === undefined) parts.push("관측 범위 확인 필요");
  if (snapshot.unobserved !== undefined) {
    const unexplained = snapshot.unobserved < 0 ? size(0) : amount(snapshot, "unobserved");
    parts.push(term(`미관측 ${unexplained}`, "설명되지 않은 사용량"));
  }
  if (snapshot.reserved_free !== undefined) {
    parts.push(term(`예약 여유 ${amount(snapshot, "reserved_free")}`, "NTFS가 비워 둔 공간"));
  }
  if (snapshot.filesystem_metadata !== undefined) parts.push(`파일시스템 메타데이터 ${amount(snapshot, "filesystem_metadata")}`);
  if (snapshot.gaps?.count !== undefined) {
    parts.push(term(`누락 ${numbers.format(snapshot.gaps.count)}건`, "읽지 못한 경로 수"));
  }
  return element("span", "", ...parts.flatMap((part, index) => index ? [" · ", part] : [part]));
}

function renderDevices() {
  const cards = state.drives.map((drive) => {
    const status = state.statuses.get(drive.letter);
    const phase = status?.data?.phase;
    const badHealth = drive.health?.ok === false || drive.health?.pending_sectors > 0 || drive.health?.reallocated_sectors > 0;
    const health = badHealth ? tag("장치 상태 확인", "warn") :
      drive.health?.ok === true ? tag("장치 정상", "good") : tag("장치 상태 미확인");
    const caption = [drive.model, drive.bus, drive.filesystem, `여유 ${amount(drive, "free")}`].filter(Boolean).join(" · ");
    const published = items(status?.data?.snapshots).find((snapshot) => snapshot.id === status?.snapshot?.id);
    const observed = drive.device_info_observed_at && drive.device_info_age_s >= 10
      ? element("span", "", `장치 정보: ${age(drive.device_info_age_s)} 관측`) : null;
    if (observed) observed.title = time(drive.device_info_observed_at);
    const media = /^virtual$/i.test(drive.bus ?? "")
      ? "가상 디스크 · 매체 미확인"
      : ({ssd: "SSD", hdd: "HDD"}[drive.media] ?? "매체 미확인");
    return element("article", "device",
      element("div", "device-title", element("strong", "", drive.letter),
        tag(media),
        drive.detachable ? tag("탈착 가능") : null, health,
        element("span", "secondary phase", phaseNames[phase] ?? "상태 확인 중")),
      element("p", "", caption, observed ? " · " : null, observed),
      element("p", "snapshot-line", snapshotLine(status?.snapshot),
        published ? ` · ${snapshotComparisonLabel(published)}` : null),
      status?.data?.failure ? element("p", "notice", status.data.failure) : null);
  });
  $("devices").replaceChildren(...(cards.length ? cards : [element("p", "secondary", "조회할 수 있는 드라이브가 없습니다.")]));
}

function showView(view) {
  state.view = view;
  for (const tab of document.querySelectorAll("[data-view]")) {
    const active = tab.dataset.view === view;
    $(tab.dataset.view).hidden = !active;
    if (active) tab.setAttribute("aria-current", "page");
    else tab.removeAttribute("aria-current");
  }
  renderRefresh();
}

function renderRefresh() {
  const current = state.view === "evidence" ? state.selected?.answer :
    state.view === "explore" ? state.inspect?.answer ?? state.tree?.answer :
    state.view === "changes" ? state.change?.answer : state.recommendation?.answer;
  const snapshot = current?.snapshot;
  const live = snapshot ? state.statuses.get(sourceVolume(current))?.snapshot?.id : null;
  const newer = state.view === "evidence" ? state.selected?.now?.latest_snapshot_id ?? live : live;
  const changed = !!(newer && snapshot?.id && snapshot.id !== newer);
  $("refresh-note").hidden = !changed;
  if (changed) {
    const isDiff = state.view === "changes" || Array.isArray(current?.data?.grown);
    $("refresh-message").textContent = isDiff ? "비교 시점보다 최신 스냅샷이 있습니다."
      : "새 스냅샷이 게시되었습니다. 지금 보고 있는 결과는 이전 스냅샷의 값입니다.";
  }
}

function evidenceAnswer(entry) {
  return typeof entry.response === "string" ? JSON.parse(entry.response) : entry.response;
}
function evidenceItem(payload) {
  const entry = payload.data?.entry ?? payload.data ?? payload.entry ?? payload;
  return { ...entry, now: entry.now ?? payload.data?.now ?? payload.now };
}
async function readEvidence(id) {
  return evidenceItem(await api(`/api/evidence/${encodeURIComponent(id)}`));
}

function brief(answer, fallback) {
  if (answer?.error?.code) return answer.error.code;
  const data = answer?.data;
  if (!data) return fallback ?? "응답 확인 중";
  if (data.summary?.free_delta !== undefined) return `여유 공간 변화 ${signedAmount(data.summary, "free_delta")}`;
  const headline = data.summary?.headline;
  if (headline?.cleanup_safe !== undefined) return `안전한 정리 ${size(headline.cleanup_safe)} · 검토 후 정리 ${size(headline.cleanup_needing_review)}`;
  if (headline?.reclaimable_safe !== undefined) return `안전한 항목 ${size(headline.reclaimable_safe)} · 미설명 ${size(headline.unexplained_allocated)}`;
  if (data.total_frees !== undefined) return `회수 가능 ${amount(data, "total_frees")} · 작업 ${data.work_count ?? items(data.work).length}건`;
  if (data.summary?.total_reclaimable !== undefined) {
    const count = items(data.findings).length + (answer.rest?.findings?.count ?? 0);
    return `회수 가능 ${amount(data.summary, "total_reclaimable")} · 규칙 ${count}건`;
  }
  if (data.stat) return `할당 ${amount(data.stat, "allocated")} · 회수 가능 ${amount(data.stat, "reclaimable")}`;
  if (data.phase) return phaseNames[data.phase] ?? data.phase;
  if (data.scan_id) return data.already_running ? "기존 스캔 재사용" : "스캔 시작";
  if (Array.isArray(data.items)) return `${data.items.length}개 표시`;
  return "응답 수신";
}

function timelineRow(entry) {
  const when = element("time", "", time(entry.at));
  const row = button("", () => selectEvidence(entry.id));
  row.append(element("span", "entry-top", when, element("span", "id", entry.id)),
    element("span", "entry-command", commandText(entry.args)),
    element("span", "entry-summary", entry.exit_code ? "오류 응답" : (entry.summary ?? "응답 확인 중")));
  if (state.selected?.entry.id === entry.id) row.setAttribute("aria-current", "true");
  $("timeline").prepend(element("li", "", row));
  return row;
}

function snapshotFromEntry(entry, answer) {
  return answer?.snapshot ?? (entry.snapshot_id ? { id: entry.snapshot_id } : null);
}
async function selectEvidence(citation) {
  const match = /^(ev-[0-9a-z]{1,32})(?:#([0-9a-z-]{1,32}))?$/.exec(citation);
  if (!match) {
    $("journal-status").textContent = "근거 ID 또는 근거 ID#항목 ID를 입력하세요.";
    return;
  }
  const [, id, itemId] = match;
  const request = ++state.evidenceRequest;
  showView("evidence");
  $("evidence-id").value = citation;
  $("journal-status").textContent = "근거를 불러오는 중";
  try {
    const entry = await readEvidence(id);
    if (request !== state.evidenceRequest) return;
    const answer = evidenceAnswer(entry);
    state.selected = { entry, answer, now: entry.now };
    for (const item of state.entries.values()) {
      if (item.entry.id === id) item.row.setAttribute("aria-current", "true");
      else item.row.removeAttribute("aria-current");
    }
    $("journal-status").textContent = "";
    renderEvidence();
    if (itemId) {
      let item = [...$("evidence-content").querySelectorAll("[data-item-id]")]
        .find((node) => node.dataset.itemId === itemId);
      if (!item) {
        const summary = answer?.data?.summary;
        const highlights = summary?.highlights ?? summary;
        const candidates = items(summary?.breakdown?.categories ?? summary?.categories).flatMap((category) => items(category.top_findings));
        const retained = items(summary?.breakdown?.retained?.top_findings);
        const referenced = [...candidates, ...retained, ...items(highlights?.top_findings), highlights?.largest_review, highlights?.largest_cleanup]
          .find((row) => row?.id === itemId);
        if (referenced) {
          item = element("article", "card", element("h3", "", "인용한 요약 항목"),
            fields(Object.entries(referenced)));
          item.dataset.itemId = itemId;
          $("evidence-comparison").after(item);
        }
      }
      if (item) {
        item.classList.add("cited-item");
        item.scrollIntoView({block: "nearest"});
      } else {
        $("journal-status").textContent = "이 기록에 해당 항목이 없습니다. 항목이 나온 페이지의 근거 ID를 확인하세요.";
      }
    }
  } catch (error) {
    if (request === state.evidenceRequest) $("journal-status").textContent = error.message;
  }
}

function recordedTargets(answer) {
  const targets = new Map();
  const data = answer?.data;
  const add = (target) => {
    if (target?.letter) targets.set(guidKey(target.volume_guid) || target.letter, target);
  };
  for (const work of items(data?.work)) {
    add(work.target);
    add(work.if_yes?.target);
    for (const alternative of items(work.alternatives)) add(alternative.target);
  }
  for (const target of items(data?.target_candidates)) add(target);
  for (const target of items(answer?.target_candidates)) add(target);
  for (const target of items(data?.summary?.target_candidates)) {
    if (![...targets.values()].some((seen) => seen.letter === target.letter)) add(target);
  }
  return [...targets.values()];
}

function comparison(selected) {
  const { entry, answer, now } = selected;
  const recorded = snapshotFromEntry(entry, answer);
  const latest = now?.latest_snapshot_id ?? state.statuses.get(sourceVolume(answer))?.snapshot?.id;
  const snapshotId = recorded?.id ?? entry.snapshot_id;
  const snapshotState = !snapshotId ? "스냅샷을 사용하지 않은 응답" :
    latest === snapshotId ? "기록과 같은 스냅샷" : latest ? "새 스냅샷 게시됨" : "최신 스냅샷을 확인할 수 없음";
  const targets = recordedTargets(answer);
  const current = element("article", "", element("h3", "", "현재"),
    element("p", "comparison-state", snapshotState),
    latest ? element("p", "id", latest) : null,
    now?.snapshot_available === false ? element("p", "notice", "당시 스냅샷은 만료되었거나 열 수 없습니다. 저장된 응답은 볼 수 있습니다.") : null);
  if (!targets.length && now?.volume_connected != null) {
    current.append(element("p", "", now.volume_connected ? "원본 볼륨 연결됨" : "원본 볼륨 연결 안 됨"));
  }
  const past = element("article", "", element("h3", "", "당시"),
    element("p", "id", snapshotId || "스냅샷 없음"),
    element("p", "", recorded?.observed_at ? snapshotLine(recorded) : time(entry.at)));
  for (const target of targets) {
    past.append(element("p", "", "대상 ", element("strong", "", target.letter), ` · 여유 ${amount(target, "free")}`));
    if (target.volume_guid) past.append(element("p", "path", target.volume_guid));
    const matched = target.volume_guid ?
      state.drives.find((drive) => guidKey(drive.volume_guid) === guidKey(target.volume_guid)) :
      state.drives.find((drive) => drive.letter === target.letter);
    const connected = targets.length === 1 && now?.volume_connected != null ?
      now.volume_connected : state.online ? !!matched : null;
    current.append(element("p", "", "대상 ", target.letter,
      connected === true ? ` · 연결됨${matched?.letter !== target.letter && matched ? ` (${matched.letter})` : ""}` :
      connected === false ? " · 연결 안 됨" : " · 연결 상태 미확인"));
  }
  return element("div", "compare", past, current);
}

function renderEvidence() {
  const selected = state.selected;
  if (!selected) return;
  const title = element("div", "title-line", element("h2", "", "당시 응답"), tag(selected.entry.id, "good"));
  const strip = comparison(selected);
  strip.id = "evidence-comparison";
  $("evidence-content").replaceChildren(title, element("p", "path context", commandText(selected.entry.args)),
    strip, viewResponse(selected.answer, selected.entry.args, true), jsonDetails("응답 JSON", selected.answer));
  renderRefresh();
}

function discardSelectedEvidence(selected) {
  if (!selected || state.selected !== selected) return;
  state.selected = null;
  state.evidenceRequest++;
  $("evidence-content").replaceChildren(element("div", "empty",
    element("h2", "", "이 근거 기록은 삭제되었습니다.")));
  renderRefresh();
}

async function refreshEvidence() {
  const selected = state.selected;
  if (!selected || state.view !== "evidence") return;
  try {
    const entry = await readEvidence(selected.entry.id);
    if (state.selected !== selected) return;
    selected.now = entry.now;
    const strip = comparison(selected);
    strip.id = "evidence-comparison";
    $("evidence-comparison")?.replaceWith(strip);
  } catch (error) {
    if (error.code === "NOT_FOUND") discardSelectedEvidence(selected);
    else if (state.selected === selected) renderRefresh();
  }
}

async function updateTimeline() {
  const selected = state.selected;
  const result = await api("/api/journal", [["limit", 500]]);
  const entries = items(result.data?.items ?? result.data?.entries ?? result.data ?? result.items);
  const retained = new Set(entries.map((entry) => entry.id));
  for (const [id, item] of state.entries) {
    if (!retained.has(id)) {
      item.row.parentElement.remove();
      state.entries.delete(id);
    }
  }
  state.summaries = state.summaries.filter(({entry}) => retained.has(entry.id));
  if (selected && !retained.has(selected.entry.id)) discardSelectedEvidence(selected);
  const previous = state.lastEntry ? entries.findIndex((entry) => entry.id === state.lastEntry) : -1;
  state.lastEntry = entries.at(-1)?.id ?? null;
  for (const entry of previous < 0 ? entries.slice(-24) : entries.slice(previous + 1)) {
    if (!entry.id) continue;
    if (state.entries.has(entry.id)) continue;
    const row = timelineRow(entry);
    state.entries.set(entry.id, { entry, row });
    if (!entry.summary) state.summaries.push({ entry, row });
  }
  $("entry-count").textContent = state.entries.size ? `${numbers.format(state.entries.size)}건` : "";
  if (!state.entries.size && !state.selected) $("journal-status").textContent = "아직 기록된 근거가 없습니다.";
  if (entries.length && $("journal-status").textContent === "아직 기록된 근거가 없습니다.") $("journal-status").textContent = "";
  loadSummaries();
}

async function loadSummaries() {
  if (state.summarizing) return;
  state.summarizing = true;
  try {
    while (state.summaries.length) {
      await Promise.all(state.summaries.splice(0, 4).map(async ({ entry, row }) => {
        if (!row.isConnected) return;
        try {
          const detail = await readEvidence(entry.id);
          if (row.isConnected) row.querySelector(".entry-summary").textContent = brief(evidenceAnswer(detail));
        } catch {
          if (row.isConnected) row.querySelector(".entry-summary").textContent = entry.exit_code ? "오류 응답" : "응답 요약 미확인";
        }
      }));
    }
  } finally {
    state.summarizing = false;
  }
}

async function updateDevices() {
  const answer = await run(["drives"]);
  state.online = true;
  state.drives = items(answer.data?.items);
  if (!state.defaultPathSet) {
    const selected = state.drives.find((drive) => drive.system) ?? state.drives[0];
    if (selected) {
      const path = selected.letter + "/";
      if (!$("explore-path").value) $("explore-path").value = path;
      if (!$("recommend-path").value) $("recommend-path").value = path;
      if (!$("changes-path").value) $("changes-path").value = path;
      state.defaultPathSet = true;
    }
  }
  const results = await Promise.allSettled(state.drives
    .filter((drive) => getVolume(drive.letter))
    .map(async (drive) => [drive.letter, await run(["status", drive.letter])]));
  state.statuses = new Map(results.filter((result) => result.status === "fulfilled").map((result) => result.value));
  renderDevices();
  renderBaselineChoices();
  if (state.view === "changes" && state.changeRequest === 0 && $("changes-path").value) readChanges();
}

let polling = false;
async function poll() {
  if (polling) return;
  polling = true;
  try {
    const [drives, timeline] = await Promise.allSettled([updateDevices(), updateTimeline()]);
    state.online = drives.status === "fulfilled";
    $("connection").textContent = state.online ? "로컬 서버 연결됨" : drives.reason.message;
    if (timeline.status === "rejected") $("journal-status").textContent = timeline.reason.message;
    await refreshEvidence();
    renderRefresh();
  } finally {
    polling = false;
  }
}

function openCurrent(path) {
  if (!getVolume(path)) return;
  showView("explore");
  $("explore-path").value = path;
  state.tree = null;
  state.treeRequest++;
  state.expanded.clear();
  $("explore-content").replaceChildren();
  $("explore-note").textContent = "";
  breadcrumbs(path);
  inspectCurrent(path);
}

function locationTable(rows) {
  return table(["경로", "할당량", "회수 가능량", "최근 수정", "누락", ""], rows.map((row) => [
    element("code", "path", row.path ?? row.extension ?? "—"),
    amount(row, "allocated"), amount(row, "reclaimable"), time(row.newest ?? row.modified),
    row.incomplete ? tag("누락", "warn") : "—",
    getVolume(row.path) ? button("현재 값으로 열기", () => openCurrent(row.path), "row-action") : "",
  ]), rows.map((row) => row.id));
}

function targetDetails(target) {
  return fields([
    ["대상", target.letter], ["볼륨 GUID", target.volume_guid],
    ["여유 공간", amount(target, "free")], ["매체", target.media],
    ["연결 방식", target.bus], ["탈착 가능", target.detachable], ["장치", target.model],
    ["장치 정보 관측 시각", target.device_info_observed_at ? time(target.device_info_observed_at) : undefined],
    ["용도", target.suitability],
    ["주의", target.warning],
  ]);
}

function actionDetails(action) {
  const box = element("div", "");
  if (!isRecord(action)) return box;
  if (action.note || action.do) box.append(element("p", "", action.note ?? action.do));
  if (action.command || action.command_template) {
    box.append(element("pre", "", action.command ?? action.command_template));
  }
  if (action.cwd && (!Array.isArray(action.cwd) || action.cwd.length)) {
    box.append(fields([["실행 위치 (cwd)", items(action.cwd).length ? action.cwd.join(" / ") : action.cwd]]));
  }
  for (const [key, title] of [["precondition", "전제"], ["loss", "정리 영향"]]) {
    if (action[key]) box.append(fields([[title, action[key]]]));
  }
  if (items(action.steps).length) {
    const steps = element("ol", "step-list");
    for (const step of action.steps) {
      steps.append(element("li", "", step.do,
        step.command || step.command_template ? element("pre", "", step.command ?? step.command_template) : null,
        step.verify ? element("p", "secondary", step.verify) : null));
    }
    box.append(steps);
  }
  if (items(action.preconditions).length) box.append(fields([["전제", action.preconditions.join(" · ")]]));
  if (items(action.undo).length) box.append(fields([["되돌리기", action.undo.join(" · ")]]));
  if (isRecord(action.bindings)) box.append(fields([["명령 변수", action.bindings]]));
  return box;
}

function renderFinding(item) {
  const card = element("article", "card",
    element("div", "title-line", element("h3", "", item.title ?? item.rule),
      tag(item.rule ?? "—"), item.risk ? tag(item.risk, item.risk === "safe" ? "good" : "warn") : null),
    fields([["할당량", amount(item, "total_allocated")], ["회수 가능량", amount(item, item.reclaimable === undefined ? "total_reclaimable" : "reclaimable")],
      ["위치", item.count === undefined ? undefined : `${item.count}곳`]]));
  if (item.incomplete) card.append(element("p", "notice", "누락된 범위가 있습니다. 관측된 값입니다."));
  if (item.id != null) card.dataset.itemId = item.id;
  if (item.activity === "active" || item.likely_recreated) card.append(tag("최근 소스 변경 · 다시 생성될 가능성"));
  if (item.activity === "idle") card.append(tag("소스 변경 30일 초과"));
  if (item.activity === "mixed") card.append(tag("최근 변경과 오래된 소스 혼재"));
  if (item.clues) card.append(element("p", "secondary", item.clues));
  if (item.details_truncated) card.append(element("p", "notice", "응답 예산에 맞춰 일부 상세를 생략했습니다."));
  if (items(item.locations).length) card.append(locationTable(item.locations));
  if (item.action) card.append(actionDetails(item.action));
  if (item.loss) card.append(fields([["정리 영향", item.loss]]));
  if (item.evidence) card.append(jsonDetails("근거 필드", item.evidence));
  if (item.rest?.count) card.append(element("p", "secondary", `위치 ${item.rest.count}곳 생략 · ${amount(item.rest, "allocated")}`));
  return card;
}

function resolvePlanMethod(plan, answer) {
  if (typeof plan.method !== "string") return plan.method;
  const definition = answer?.methods?.[plan.method];
  return definition ? { ...definition, bindings: plan.bindings } : null;
}

function resolvePlanTarget(plan, answer) {
  if (typeof plan.target !== "string") return plan.target;
  return items(answer?.target_candidates).find((target) => target.letter === plan.target) ?? {letter: plan.target};
}

function placementDetailArgs(args, id) {
  const omitted = new Set(["--item", "--only", "--cursor", "--max-bytes", "--pretty"]);
  const result = ["placement", "--item", id, "--max-bytes", "32768"];
  for (let i = 1; i < args.length; i++) {
    const part = args[i];
    const option = part.split("=", 1)[0];
    if (!omitted.has(option)) result.push(part);
    else if (part === option && option !== "--pretty") i++;
  }
  return result;
}

function renderWork(item, answer, args, recorded) {
  const subject = item.subject ?? item;
  const title = item.title ?? subject.path ?? item.kind ?? recommendations[item.recommendation] ?? "권고";
  const card = element("article", "card",
    element("div", "title-line", element("h3", title === subject.path ? "path" : "", title),
      item.requires_review ? tag("검토 필요 · requires_review", "warn") : null,
      item.blocked ? tag("실행 불가", "warn") : null),
    subject.path && title !== subject.path ? element("p", "path", subject.path) : null,
    fields([["할당량", amount(subject, "allocated")], ["회수 가능량", amount(item, "frees_on_source")]]));
  if (item.reason) card.append(element("p", "secondary", item.reason));
  if (item.coverage_note) card.append(element("p", "secondary", item.coverage_note));
  if (item.review_blocked_reason) card.append(element("p", "notice", item.review_blocked_reason));
  if (item.clues) card.append(element("p", "secondary", item.clues));
  if (item.id != null) card.dataset.itemId = item.id;
  if (item.activity === "active" || item.likely_recreated) card.append(tag("최근 소스 변경 · 다시 생성될 가능성"));
  if (item.activity === "idle") card.append(tag("소스 변경 30일 초과"));
  if (items(item.excludes).length) card.append(fields([["별도 정리 항목", item.excludes.map((entry) =>
    `${entry.id} · ${amount(entry, "allocated")}`).join(" / ")]]));
  if (getVolume(subject.path)) card.append(button("현재 값으로 열기", () => openCurrent(subject.path), "row-action"));
  if (item.question) card.append(element("p", "notice", "사용자에게 확인 · ", item.question));
  if (item.blocked_reason) card.append(element("p", "notice", item.blocked_reason));
  if (subject.incomplete || item.incomplete) card.append(element("p", "notice", "누락된 범위가 있습니다."));
  if (item.details_truncated) card.append(element("p", "notice", "응답 예산에 맞춰 일부 상세를 생략했습니다."));
  const target = resolvePlanTarget(item, answer);
  const method = resolvePlanMethod(item, answer);
  if (target) card.append(targetDetails(target));
  if (method) card.append(actionDetails(method));
  if (item.if_yes) {
    const plan = item.if_yes;
    const target = resolvePlanTarget(plan, answer);
    const method = resolvePlanMethod(plan, answer);
    card.append(element("div", "",
      element("h4", "section-title", `‘예’일 때 · ${recommendations[plan.recommendation] ?? plan.method ?? "검토"}`),
      fields([["원본에서 회수", amount(plan, "frees_on_source")],
        ["대상 필요 공간", plan.needs_on_target === undefined ? undefined : amount(plan, "needs_on_target")]]),
      method && target ? targetDetails(target) : target ? element("p", "secondary", `대상 ${target.letter}`) : null,
      method ? actionDetails(method) : null,
      plan.method_note ? element("p", "secondary", plan.method_note) : null,
      plan.blocked_reason ? element("p", "notice", plan.blocked_reason) : plan.blocked ? tag("실행 불가", "warn") : null));
  }
  if (items(item.locations).length) {
    card.append(table(["경로", "할당량", "실행 위치 (cwd)", ""], item.locations.map((location) => [
      element("code", "path", location.path), amount(location, "allocated"), element("code", "path", location.cwd ?? "—"),
      getVolume(location.path) ? button("현재 값으로 열기", () => openCurrent(location.path), "row-action") : "",
    ])));
  }
  for (const alternative of items(item.alternatives)) {
    const target = resolvePlanTarget(alternative, answer);
    const method = resolvePlanMethod(alternative, answer);
    card.append(element("details", "",
      element("summary", "", `대안 · ${recommendations[alternative.recommendation] ?? alternative.recommendation ?? "검토"}`),
      alternative.question ? element("p", "notice", alternative.question) : null,
      target ? targetDetails(target) : null,
      method ? actionDetails(method) : null,
      ...(alternative.blocked_reason ? [element("p", "notice", alternative.blocked_reason)] : [])));
  }
  if (item.evidence) card.append(jsonDetails("근거 필드", item.evidence));
  if (item.detail) card.append(jsonDetails("관찰 필드", item.detail));
  if (item.id && args?.[0] === "placement") card.append(placementDetailButton(item.id, args, recorded));
  return card;
}

function placementDetailButton(id, args, recorded) {
  const panel = element("div", "");
  const trigger = button(recorded ? "현재 상세 보기" : "상세 보기", async () => {
    trigger.disabled = true;
    panel.replaceChildren(element("p", "secondary", "상세를 읽는 중"));
    try {
      const answer = await run(placementDetailArgs(args, id));
      panel.replaceChildren(renderWork(answer.data.item, answer));
    } catch (error) {
      panel.replaceChildren(element("p", "notice", error.message));
      trigger.disabled = false;
    }
  }, "row-action");
  return element("div", "", trigger, panel);
}

function renderRecommendationGroups(data, answer, args, recorded) {
  const container = element("div", "cards");
  const work = items(data.work);
  const findings = items(data.findings);
  const kept = items(data.kept);
  for (const [name, label] of Object.entries(recommendations)) {
    const cards = work.filter((item) => item.recommendation === name).map((item) => renderWork(item, answer, args, recorded));
    if (name === "cleanup_safe" || name === "review" || name === "keep_on_ssd") {
      for (const item of findings) {
        const recommendation = item.recommendation ?? (item.risk === "safe" ? "cleanup_safe" : "review");
        if (recommendation === name) cards.push(renderFinding(item));
      }
    }
    if (name === "keep_on_ssd") cards.push(...kept.map((item) => renderWork(item, answer, args, recorded)));
    if (cards.length) container.append(element("section", "cards", element("h3", "section-title", label), ...cards));
  }
  return container;
}

function viewResponse(answer, args, recorded = false) {
  const content = element("div", "");
  if (!answer) return element("p", "secondary", "저장된 응답이 없습니다.");
  if (answer.ok === false) {
    return element("div", "notice", element("strong", "", answer.error?.code ?? "오류"),
      element("p", "", answer.error?.message ?? ""), element("p", "", answer.error?.hint ?? ""));
  }
  const data = answer.data ?? {};
  if (Array.isArray(data.grown)) return viewChanges(answer);
  const summary = data.summary;
  if (data.path) content.append(element("p", "context path", data.path));
  if (answer.page?.details_omitted) content.append(element("p", "notice", "응답 예산에 맞춰 일부 상세를 생략했습니다."));
  if (summary) {
    const headline = summary.headline;
    if (headline) {
      content.append(fields([
        ...[
          ["안전한 정리 회수량", "cleanup_safe"],
          ["검토가 필요한 정리 회수량", "cleanup_needing_review"],
          ["질문에 답한 후 이동 가능 상한", "review_max_possible_move"],
          ["안전한 항목의 회수 가능량", "reclaimable_safe"],
          ["검토가 필요한 회수 가능량", "reclaimable_needs_review"],
          ["미설명 할당량", "unexplained_allocated"],
        ].map(([label, key]) => [label, headline[key] === undefined ? undefined : size(headline[key])]),
        ["안전한 정리 전후 여유 공간", headline.source_free
          ? `${size(headline.source_free.before)} → ${size(headline.source_free.after_safe_cleanup)}` : undefined],
      ]));
    } else content.append(fields([
      ...[
        ["분류된 할당량", summary, "total_allocated"],
        ["규칙의 회수 가능량", summary, "total_reclaimable"],
        ["정리 후 예상 여유 공간", summary, "source_free_after_cleanup"],
        ["관측 시 여유 공간", summary, "source_free_before"],
        ["예상 회수량", data, "total_frees"],
        ["검토 후 이동 가능 상한", summary, "review_max_possible_move"],
        ["미설명 할당량", summary, "unexplained_total_allocated"],
      ].map(([label, row, key]) => [label, row[key] === undefined ? undefined : amount(row, key)]),
    ]));
    const unexplained = summary.highlights?.unexplained_top ?? summary.unexplained_top;
    if (items(unexplained).length) {
      content.append(element("h3", "section-title", "미설명 위치"), locationTable(unexplained));
    }
    const retained = summary.breakdown?.retained;
    if (retained) {
      content.append(element("p", "secondary",
        `유지할 관리 항목 ${retained.count}건 · ${amount(retained, "allocated")}`));
    }
    const sectionLabels = { cleanup: "정리", review: "검토", kept: "SSD 유지", observations: "관찰", unexplained: "미설명 위치" };
    if (items(answer.next).length) {
      content.append(element("h3", "section-title", "자세히 보기"));
      for (const entry of answer.next) {
        const section = / --only ([a-z]+)$/.exec(entry.command)?.[1];
        const count = summary.sections?.[section]?.count;
        content.append(recorded || !args || !sectionLabels[section]
          ? element("p", "path", entry.command)
          : button(`${sectionLabels[section]}${count == null ? "" : ` ${count}건`}`,
            () => readRecommendation(data.path, args[0], section), "row-action"));
      }
    }
    const candidates = answer.target_candidates ?? summary.target_candidates;
    if (items(candidates).length) {
      content.append(element("h3", "section-title", "대상 후보"), ...candidates.map(targetDetails));
    }
    content.append(jsonDetails("요약 필드", summary));
  }
  const groupedMedia = data.largest_grouped_media ?? summary?.highlights?.largest_grouped_media;
  if (groupedMedia) {
    content.append(element("h3", "section-title", "폴더 권고에 포함된 미디어"),
      locationTable([groupedMedia]),
      element("p", "secondary", groupedMedia.group_reason),
      element("p", "path secondary", groupedMedia.grouped_under));
  }
  if (data.stat) {
    const stat = data.stat;
    content.append(fields([["할당량", amount(stat, "allocated")], ["논리 크기", amount(stat, "logical")],
      ["회수 가능량", amount(stat, "reclaimable")], ["최근 수정", time(stat.newest)], ["하드링크", stat.links]]));
    if (data.incomplete || stat.incomplete) content.append(element("p", "notice", "누락된 범위가 있습니다."));
    if (items(data.hardlink_paths).length) {
      content.append(element("h3", "section-title", "하드링크"), locationTable(data.hardlink_paths.map((path) => ({ path }))));
    }
    if (items(data.rules).length) content.append(jsonDetails("일치한 규칙", data.rules));
    if (items(data.outside_hardlinks).length) content.append(jsonDetails("범위 밖 하드링크", data.outside_hardlinks));
  }
  if (items(data.items).length) {
    if (data.items[0].letter) {
      content.append(table(["볼륨", "매체", "여유", "탈착", "GUID"], data.items.map((drive) => [
        drive.letter, drive.media, amount(drive, "free"), display(drive.detachable), element("code", "path", drive.volume_guid),
      ])));
    } else {
      content.append(locationTable(data.items));
    }
  }
  if (items(data.unexplained).length) content.append(element("h3", "section-title", "미설명 위치"), locationTable(data.unexplained));
  if (data.item) content.append(renderWork(data.item, answer));
  if (items(data.findings).length || items(data.work).length || items(data.kept).length) {
    content.append(renderRecommendationGroups(data, answer, args, recorded));
  }
  if (items(data.observations).length) {
    content.append(element("h3", "section-title", "관찰"),
      table(["경로", "종류", "할당량", "단서", ""], data.observations.map((row) => [
        element("code", "path", row.path), row.kind, amount(row, "allocated"),
        row.clues ?? (row.age_days == null ? "—" : `${row.age_days}일`),
        row.id && args?.[0] === "placement" ? placementDetailButton(row.id, args, recorded) : "",
      ]), data.observations.map((row) => row.id)), jsonDetails("관찰 필드", data.observations));
  }
  const outside = answer.rest?.unexplained?.outside_list;
  if (outside) content.append(element("p", "context secondary", `목록 밖 미설명 할당 ${outside.count}개 경로 · ${size(outside.allocated)}`));
  if (answer.rest?.count) content.append(element("p", "context secondary", answer.view === "summary"
    ? `별도로 볼 세부 항목 ${answer.rest.count}건`
    : `생략한 행 ${answer.rest.count}개 · ${amount(answer.rest, "allocated")}`));
  if (!content.childNodes.length) content.append(fields(Object.entries(data)));
  return content;
}

function parentPath(path) {
  const normalized = path.replaceAll("/", "\\").replace(/\\+$/, "");
  const index = normalized.lastIndexOf("\\");
  return index < 0 ? null : normalized.slice(0, Math.max(3, index));
}
function breadcrumbs(path) {
  const parts = path.replaceAll("/", "\\").split("\\").filter(Boolean);
  const crumbs = [];
  for (const [index, part] of parts.entries()) {
    const target = parts.slice(0, index + 1).join("\\") + (index === 0 ? "\\" : "");
    if (index) crumbs.push(element("span", "secondary", "›"));
    crumbs.push(button(part, () => loadTree(target), "link-button"));
  }
  $("breadcrumbs").replaceChildren(...crumbs);
  $("explore-up").disabled = !parentPath(path);
}

function treeArguments(path, order) { return ["top", path, "-n", "500", "--by", order, "--max-bytes", "32768"]; }
async function loadTree(path) {
  if (!path) { $("explore-note").textContent = "조회할 경로를 입력하세요."; return; }
  const request = ++state.treeRequest;
  state.inspectRequest++;
  state.inspect = null;
  $("current-inspect").hidden = true;
  $("explore-note").textContent = "경로를 읽는 중";
  const order = $("explore-order").value;
  try {
    const args = treeArguments(path, order);
    const answer = await run(args);
    if (request !== state.treeRequest) return;
    state.tree = { answer, path: answer.data.path ?? path, order, args };
    state.expanded.clear();
    $("explore-path").value = state.tree.path;
    renderTree();
  } catch (error) {
    if (request === state.treeRequest) $("explore-note").textContent = error.message;
  }
}

async function readTreePage(tree, trigger) {
  const cursor = nextCursor(tree.answer);
  if (!cursor || trigger.disabled) return;
  trigger.disabled = true;
  try {
    const page = await run([...tree.args, "--cursor", cursor]);
    if (state.tree !== tree) return;
    tree.answer.data.items.push(...items(page.data.items));
    updatePage(tree.answer, page);
    renderTree();
  } catch (error) {
    if (state.tree === tree) $("explore-note").textContent = error.message;
  } finally {
    trigger.disabled = false;
  }
}

async function expand(row) {
  const tree = state.tree;
  if (state.expanded.has(row.path)) {
    state.expanded.delete(row.path);
    renderTree();
    return;
  }
  const branch = {};
  state.expanded.set(row.path, branch);
  renderTree();
  try {
    const reply = await run(treeArguments(row.path, tree.order));
    if (state.tree !== tree || state.expanded.get(row.path) !== branch) return;
    if (reply.snapshot?.id !== tree.answer.snapshot?.id) {
      state.expanded.delete(row.path);
      $("explore-note").textContent = "새 스냅샷이 게시되었습니다. 최신 결과를 열어 이 폴더를 펼치세요.";
      return;
    }
    branch.answer = reply;
  } catch (error) {
    branch.error = error.message;
  } finally {
    if (state.tree === tree && state.expanded.get(row.path) === branch) renderTree();
  }
}

function renderTree() {
  const tree = state.tree;
  if (!tree) return;
  const answer = tree.answer;
  const rootTotal = answer.data.scope_allocated ?? 1;
  const rows = [];
  let shared = answer.data.shared_by_hardlinks;
  function add(entries, depth) {
    for (const row of entries) {
      const isDir = row.kind === "dir";
      const branch = state.expanded.get(row.path);
      const path = row.path ?? "";
      const name = path.split(/[\\/]/).filter(Boolean).at(-1) ?? path;
      const meter = element("meter");
      meter.max = Math.max(1, rootTotal);
      meter.value = Math.min(rootTotal, row.allocated ?? 0);
      meter.setAttribute("aria-label", `범위 중 ${amount(row, "allocated")}`);
      rows.push([
        element("span", "tree-name", depth ? "↳ ".repeat(depth) : "",
          isDir ? button(branch ? "−" : "+", () => expand(row), "row-action") : null,
          button(name || "—", () => isDir ? loadTree(path) : inspectCurrent(path), "link-button")),
        element("div", "meter-cell", amount(row, "allocated"), meter), amount(row, "reclaimable"),
        row.files === undefined ? "—" : numbers.format(row.files), time(row.newest),
        row.incomplete ? tag("누락", "warn") : "—",
        button("현재 값으로 열기", () => inspectCurrent(path), "row-action"),
      ]);
      if (branch?.answer) {
        shared ||= branch.answer.data.shared_by_hardlinks;
        add(items(branch.answer.data.items), depth + 1);
        if (branch.answer.rest?.count) rows.push([`↳ 생략 ${branch.answer.rest.count}개`, "—", "—", "—", "—", "—", button("폴더 열기", () => loadTree(path), "row-action")]);
      } else if (branch?.error) {
        rows.push([element("span", "notice", branch.error), "—", "—", "—", "—", "—", ""]);
      }
    }
  }
  add(items(answer.data.items), 0);
  breadcrumbs(tree.path);
  const status = snapshotLine(answer.snapshot);
  $("explore-note").replaceChildren(status, shared ? " · 하드링크로 자식 합계가 부모보다 클 수 있습니다." : "");
  const result = rows.length ? table(["이름", "할당량", "회수 가능량", "파일 수", "최근 수정", "누락", ""], rows) :
    element("p", "secondary", "표시할 자식 항목이 없습니다.");
  $("explore-content").replaceChildren(result);
  if (nextCursor(answer)) $("explore-content").append(button("더 보기", (event) => readTreePage(tree, event.currentTarget), "load-more"));
  renderRefresh();
}

async function inspectCurrent(path) {
  const request = ++state.inspectRequest;
  state.inspect = null;
  const panel = $("current-inspect");
  panel.hidden = false;
  panel.replaceChildren(element("p", "secondary", "현재 값을 읽는 중"));
  try {
    const answer = await run(["explain", path, "--max-bytes", "32768"]);
    if (request !== state.inspectRequest) return;
    state.inspect = {path, answer};
    panel.replaceChildren(element("div", "title-line", element("h3", "", "현재 값"),
      button("닫기", () => { panel.hidden = true; state.inspectRequest++; state.inspect = null; renderRefresh(); })),
      element("p", "secondary", snapshotLine(answer.snapshot)), viewResponse(answer));
    renderRefresh();
  } catch (error) {
    if (request === state.inspectRequest) panel.replaceChildren(element("p", "notice", error.message));
  }
}

async function readRecommendation(path, command, section) {
  const request = ++state.recommendationRequest;
  state.recommendation = null;
  $("recommend-content").replaceChildren();
  renderRefresh();
  if (!path) { $("recommend-note").textContent = "조회할 범위를 입력하세요."; return; }
  $("recommend-note").textContent = "권고를 읽는 중";
  const args = [command, path, "--max-bytes", "32768"];
  if (section) args.push("--only", section);
  try {
    const answer = await run(args);
    if (request !== state.recommendationRequest) return;
    state.recommendation = { answer, args };
    renderRecommendation();
  } catch (error) {
    if (request === state.recommendationRequest) $("recommend-note").textContent = error.message;
  }
}

function renderRecommendation() {
  const item = state.recommendation;
  if (!item) return;
  $("recommend-note").replaceChildren(snapshotLine(item.answer.snapshot));
  $("recommend-content").replaceChildren(viewResponse(item.answer, item.args));
  if (nextCursor(item.answer)) {
    $("recommend-content").append(button("더 보기", async (event) => {
      const trigger = event.currentTarget;
      if (trigger.disabled) return;
      trigger.disabled = true;
      try {
        const next = await run([...item.args, "--cursor", nextCursor(item.answer)]);
        if (state.recommendation !== item) return;
        for (const field of ["work", "kept", "findings", "unexplained", "observations"]) {
          if (Array.isArray(next.data[field])) {
            item.answer.data[field] = [...items(item.answer.data[field]), ...next.data[field]];
          }
        }
        updatePage(item.answer, next);
        renderRecommendation();
      } catch (error) {
        if (state.recommendation === item) $("recommend-note").textContent = error.message;
      } finally {
        trigger.disabled = false;
      }
    }, "load-more"));
  }
  renderRefresh();
}

const snapshotRoles = { latest: "최신", previous: "직전", "1d": "1일 기준", "7d": "7일 기준" };

function snapshotAgeLabel(observedAt, ageSeconds, reference = Date.now()) {
  const observed = Date.parse(observedAt);
  const seconds = Number.isFinite(ageSeconds) ? ageSeconds : Math.floor((reference - observed) / 1000);
  return Number.isFinite(seconds) ? `${changeInterval(Math.max(0, seconds))} 전` : "경과 시간 미확인";
}

function snapshotComparisonLabel(snapshot) {
  const backend = snapshot.backend?.toUpperCase() || "백엔드 미확인";
  const eligible = snapshot.stable_file_ids === true ? "비교 가능"
    : snapshot.stable_file_ids === false ? "비교 불가" : "비교 가능 여부 미확인";
  return `${backend} · ${eligible}`;
}

function renderBaselineChoices() {
  const select = $("changes-from");
  const volume = getVolume($("changes-path").value);
  const snapshots = items(state.statuses.get(volume)?.data?.snapshots);
  const choices = snapshots.filter((snapshot) => !items(snapshot.roles).includes("latest"));
  const signature = JSON.stringify([volume, choices.map((snapshot) => snapshot.id)]);
  if (select.dataset.catalog !== signature) {
    const selection = select.value;
    const keepSelection = select.dataset.volume === volume;
    select.dataset.catalog = signature;
    select.dataset.volume = volume ?? "";
    const options = choices.map((snapshot) => new Option("", snapshot.id));
    select.replaceChildren(new Option("자동 · 약 24시간 전 또는 가장 오래된 시점", "auto"), ...options);
    if (keepSelection && choices.some((snapshot) => snapshot.id === selection)) select.value = selection;
  }
  choices.forEach((snapshot, index) => {
    const roles = items(snapshot.roles).map((role) => snapshotRoles[role] ?? role).join(" / ");
    const label = [time(snapshot.observed_at), snapshotAgeLabel(snapshot.observed_at, snapshot.age_s),
      roles, snapshotComparisonLabel(snapshot), snapshot.id.slice(-8)].filter(Boolean).join(" · ");
    if (select.options[index + 1].textContent !== label) select.options[index + 1].textContent = label;
  });
}

function signedAmount(row, key) {
  if (!Number.isFinite(row?.[key])) return "—";
  return row[key + "_h"] ?? ((row[key] > 0 ? "+" : "") + size(row[key]));
}

function changeInterval(seconds) {
  if (!Number.isFinite(seconds)) return "—";
  let remaining = Math.abs(seconds);
  const parts = [];
  for (const [unit, scale] of [["일", 86400], ["시간", 3600], ["분", 60], ["초", 1]]) {
    const count = Math.floor(remaining / scale);
    if (count) parts.push(`${numbers.format(count)}${unit}`);
    remaining %= scale;
  }
  const clockTime = parts.join(" ") || "0초";
  return seconds < 0 ? `${clockTime} · 역순` : clockTime;
}

function changeRows(rows, moved) {
  const headers = moved
    ? ["이전 경로", "이후 경로", "이후 할당량", "누락", ""]
    : ["경로", "할당 변화", "이전 할당량", "이후 할당량", "파일 수 변화", "누락", ""];
  return table(headers, rows.map((row) => {
    const path = moved ? row.moved_to : row.path;
    const open = row.exists_now && getVolume(path)
      ? button("현재 값으로 열기", () => openCurrent(path), "row-action") : "";
    const coverage = row.incomplete ? tag("누락 · 증감 불확실", "warn")
      : row.details_truncated ? tag("상세 생략") : "—";
    if (moved) return [element("code", "path", row.moved_from ?? "—"), element("code", "path", path ?? "—"),
      amount(row, "new_allocated"), coverage, open];
    const count = row.files_delta;
    const rolledUp = row.rolled_up > 0;
    const change = row.rollup === "decreases" || (row.rollup == null && row.allocated_delta < 0) ? "감소" : "증가";
    const allocation = (which) => {
      const wholeDirectory = "dir_" + which;
      const value = amount(row, row[wholeDirectory] == null ? which : wholeDirectory);
      return rolledUp ? `${value} · 폴더 전체` : value;
    };
    return [element("div", "", element("code", "path", path ?? "—"),
      rolledUp ? element("div", "secondary", `하위 작은 ${change} ${numbers.format(row.rolled_up)}건 합산`) : null),
      signedAmount(row, "allocated_delta"), allocation("old_allocated"), allocation("new_allocated"),
      Number.isFinite(count) ? `${count > 0 ? "+" : ""}${numbers.format(count)}` : "—", coverage, open];
  }));
}

function viewChanges(answer) {
  const data = answer.data;
  const summary = data.summary;
  const content = element("div", "");
  if (data.path) content.append(element("p", "context path", data.path));
  if (answer.page?.details_omitted) content.append(element("p", "notice", "응답 예산에 맞춰 일부 상세를 생략했습니다."));
  if (summary) {
    const observedAt = Date.parse(answer.snapshot?.observed_at);
    const reference = Number.isFinite(observedAt) && Number.isFinite(answer.snapshot?.age_s)
      ? observedAt + answer.snapshot.age_s * 1000 : Date.now();
    const snapshot = (at, id, ageSeconds) => {
      const timestamp = `${time(at)} · ${snapshotAgeLabel(at, ageSeconds, reference)}`;
      if (!id) return timestamp;
      const identifier = element("code", "secondary", id.slice(-8));
      identifier.title = id;
      return element("span", "", timestamp, " · ", identifier);
    };
    content.append(fields([
      ["기준 시점", snapshot(summary.old_observed_at, summary.old_snapshot_id, summary.old_age_s)],
      ["비교 시점", snapshot(summary.new_observed_at ?? answer.snapshot?.observed_at,
        summary.new_snapshot_id ?? answer.snapshot?.id, summary.new_age_s)],
      ["간격", changeInterval(summary.interval_s)],
      ...[
        ["볼륨 여유 공간 변화", "free_delta"],
        ["볼륨 관측 할당 변화", "observed_allocated_delta"],
        ["조회 범위 할당 변화", "scope_allocated_delta"],
        ["관측 파일로 설명되지 않은 변화", "unexplained_delta"],
        ["NTFS 예약 여유 변화", "reserved_free_delta"],
        ["파일시스템 메타데이터 변화", "non_data_metadata_delta"],
        ["나머지 미설명 변화", "other_unexplained_delta"],
      ].filter(([, key]) => summary[key] != null).map(([label, key]) => [label, signedAmount(summary, key)]),
      ["같은 볼륨에서 이동", summary.moves ? `${summary.moves.count}건`
        : summary.moved_bytes === undefined ? undefined : amount(summary, "moved_bytes")],
    ]));
    const baselineAge = summary.baseline_choice?.used_age_s;
    if (Number.isFinite(baselineAge) && (baselineAge < 43200 || baselineAge > 129600)) {
      content.append(element("p", "notice", `12~36시간 구간에 비교할 스냅샷이 없어 가장 오래된 보존본을 사용했습니다 · ${changeInterval(baselineAge)} 간격`));
    }
    if (Number.isFinite(summary.interval_s) && Math.abs(summary.interval_s) < 300) {
      content.append(element("p", "notice", "스냅샷 간격이 5분 미만입니다. 더 오래된 기준 시점을 선택하면 더 긴 기간을 비교할 수 있습니다."));
    }
    if (summary.unexplained_basis === "ntfs_reserved_free") {
      content.append(element("p", "notice", "미설명 변화의 대부분은 파일 할당과 별개인 NTFS 예약 여유 공간 변화입니다."));
    }
  }
  if (data.incomplete) content.append(element("p", "notice", "일부 경로를 읽지 못해 증감이 불확실할 수 있습니다."));
  if (data.note) content.append(element("p", "secondary", "보존된 두 시점 사이의 변화만 설명할 수 있습니다."));
  for (const [key, label] of [["grown", "늘어난 항목"], ["shrunk", "줄어든 항목"], ["moved", "이동한 항목"]]) {
    const rows = items(data[key]);
    content.append(element("h3", "section-title", label),
      rows.length ? changeRows(rows, key === "moved") : element("p", "secondary", "표시된 항목 없음"));
  }
  if (answer.rest?.count) content.append(element("p", "secondary",
    `생략 ${numbers.format(answer.rest.count)}건 · 할당 변화 합계 ${signedAmount(answer.rest, "allocated_delta")}`));
  return content;
}

async function readChanges() {
  const path = $("changes-path").value.trim();
  if (!path) {
    $("changes-note").textContent = "조회할 경로를 입력하세요.";
    return;
  }
  const request = ++state.changeRequest;
  state.change = null;
  $("changes-content").replaceChildren();
  $("changes-note").textContent = "두 스냅샷을 비교하는 중";
  renderRefresh();
  renderBaselineChoices();
  const args = ["diff", path, "--from", $("changes-from").value, "--max-bytes", "32768"];
  try {
    const answer = await run(args);
    if (request !== state.changeRequest) return;
    state.change = { args, answer };
    renderChanges();
  } catch (error) {
    if (request !== state.changeRequest) return;
    const message = {
      NO_BASELINE: "비교할 기준 스냅샷이 없습니다. 보존된 시점을 선택하거나 다음 스캔을 완료한 뒤 다시 비교하세요.",
      UNSTABLE_BASELINE: "선택한 스냅샷의 파일 ID를 비교할 수 없습니다. MFT로 스캔한 스냅샷 두 개로 다시 비교하세요.",
    }[error.code];
    $("changes-note").textContent = message ?? error.message;
    if (message && error.hint) $("changes-content").append(element("p", "secondary", error.hint));
  }
}

function renderChanges() {
  const change = state.change;
  $("changes-note").replaceChildren(snapshotLine(change.answer.snapshot));
  $("changes-content").replaceChildren(viewChanges(change.answer));
  if (nextCursor(change.answer)) {
    $("changes-content").append(button("더 보기", async (event) => {
      const trigger = event.currentTarget;
      trigger.disabled = true;
      try {
        const page = await run([...change.args, "--cursor", nextCursor(change.answer)]);
        if (state.change !== change) return;
        for (const section of ["grown", "shrunk", "moved"]) {
          change.answer.data[section].push(...items(page.data[section]));
        }
        updatePage(change.answer, page);
        renderChanges();
      } catch (error) {
        if (state.change === change) $("changes-note").textContent = error.message;
      } finally {
        trigger.disabled = false;
      }
    }, "load-more"));
  }
  renderRefresh();
}

document.querySelectorAll("[data-view]").forEach((tab) => tab.addEventListener("click", () => {
  const view = tab.dataset.view;
  showView(view);
  if (view === "explore" && !state.tree) loadTree($("explore-path").value);
  if (view === "recommend" && !state.recommendation) readRecommendation($("recommend-path").value, $("recommend-kind").value);
  if (view === "changes" && !state.change) readChanges();
}));
$("evidence-search").addEventListener("submit", (event) => {
  event.preventDefault();
  selectEvidence($("evidence-id").value.trim().toLowerCase());
});
$("explore-form").addEventListener("submit", (event) => {
  event.preventDefault();
  loadTree($("explore-path").value.trim());
});
$("explore-order").addEventListener("change", () => loadTree(state.tree?.path ?? $("explore-path").value));
$("explore-up").addEventListener("click", () => {
  const parent = parentPath(state.tree?.path ?? $("explore-path").value);
  if (parent) loadTree(parent);
});
$("recommend-form").addEventListener("submit", (event) => {
  event.preventDefault();
  readRecommendation($("recommend-path").value.trim(), $("recommend-kind").value);
});
$("recommend-kind").addEventListener("change", () => {
  readRecommendation($("recommend-path").value.trim(), $("recommend-kind").value);
});
$("changes-form").addEventListener("submit", (event) => {
  event.preventDefault();
  readChanges();
});
$("changes-path").addEventListener("input", renderBaselineChoices);
$("changes-from").addEventListener("change", readChanges);
$("refresh-view").addEventListener("click", () => {
  if (state.view === "explore") {
    if (state.inspect) inspectCurrent(state.inspect.path);
    else loadTree(state.tree?.path ?? $("explore-path").value);
  } else if (state.view === "recommend") {
    readRecommendation($("recommend-path").value, $("recommend-kind").value);
  } else if (state.view === "changes") {
    readChanges();
  } else if (state.selected) {
    const { answer, entry } = state.selected;
    const path = answer?.data?.path ?? (answer?.snapshot?.volume ? `${answer.snapshot.volume}/` : $("explore-path").value);
    const command = items(entry.args).find((arg) => arg === "insights" || arg === "placement");
    if (entry.args?.[0] === "diff") {
      showView("changes");
      $("changes-path").value = path;
      renderBaselineChoices();
      const old = answer?.data?.summary?.old_snapshot_id;
      const baseline = $("changes-from");
      if ([...baseline.options].some((option) => option.value === old)) baseline.value = old;
      readChanges();
    } else if (command) {
      showView("recommend");
      $("recommend-path").value = path;
      $("recommend-kind").value = command;
      readRecommendation(path, command);
    } else {
      showView("explore");
      $("explore-path").value = path;
      loadTree(path);
    }
  }
});

if (token) {
  poll();
  setInterval(poll, 1500);
} else {
  $("connection").textContent = "tsa serve에서 토큰이 포함된 주소를 열어 주세요.";
}
