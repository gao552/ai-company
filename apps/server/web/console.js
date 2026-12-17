const app = document.querySelector("#app"),
  modal = document.querySelector("#modal"),
  toast = document.querySelector("#toast");
const paths = {
  home: "M3 10 12 3l9 7v10H3z M9 20v-7h6v7",
  org: "M9 3h6v5H9zM12 8v4M5 16v-4h14v4M2 16h6v5H2zM16 16h6v5h-6z",
  user: "M16 21v-2a6 6 0 0 0-6-6H8a6 6 0 0 0-6 6v2 M13 7a4 4 0 1 1-8 0 4 4 0 1 1 8 0 M17 4a4 4 0 0 1 0 7 M18 14q4 1 4 6",
  job: "M3 7h18v13H3z M8 7V4h8v3M3 12q9 4 18 0M12 12v3",
  check: "M9 5H5v16h14V5h-4 M9 3h6v4H9z M8 14l3 3 5-6",
  history: "M4 10a8.5 8.5 0 1 1 2 8M4 4v6h6M12 7v5l4 2",
  refresh: "M21 4v6h-6M3 20v-6h6M21 10a9 9 0 0 0-16-4M3 14a9 9 0 0 0 16 4",
  plus: "M5 12h14M12 5v14",
  close: "M6 6l12 12M18 6 6 18",
  exit: "M11 4H4v16h7M9 12h12M17 8l4 4-4 4",
  crown: "M3 6l5 5 4-7 4 7 5-5-2 11H5z M6 20h12",
  building:
    "M3 21h18M5 21V4h10v17M15 10h5v11M8 8h1M11 8h1M8 12h1M11 12h1M9 21v-5h2v5",
  code: "M8 6l-6 6 6 6M16 6l6 6-6 6M14 4l-4 16",
  box: "M3 7l9-5 9 5v10l-9 5-9-5zM3 7l9 5 9-5M12 12v10",
  pen: "M14 6l4 4M4 20l1-5L17 3l4 4L9 19z",
  shield: "M12 2l8 4v6q0 6-8 10-8-4-8-10V6z M8 12l3 3 5-6",
};
const icon = (k) =>
  `<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="${paths[k]}"/></svg>`;
const brand = `<div class="brand"><svg class="logo" viewBox="0 0 40 40" aria-hidden="true"><rect width="40" height="40" rx="11" fill="#087763"/><path d="M7 28 17 10h7L14 28z" fill="white"/><path d="M22 17 29 28H18z" fill="#99ead0"/><circle cx="29" cy="11" r="3" fill="#99ead0"/></svg>AI Company</div>`;
const esc = (x) =>
  String(x ?? "").replace(
    /[&<>"']/g,
    (c) =>
      ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[
        c
      ],
  );
const pages = {
  home: "公司概览",
  org: "组织架构",
  user: "员工名册",
  job: "岗位管理",
  check: "审批中心",
  history: "操作记录",
};
const status = {
  pending: "待审批",
  approved: "待执行",
  failed: "执行失败",
  executed: "已执行",
  rejected: "已驳回",
  withdrawn: "已撤回",
  cancelled: "已取消",
  executing: "执行中",
};
const actions = {
  "agent.hired": "招聘员工",
  "agent.updated": "更新档案",
  "position.created": "创建岗位",
  "position.updated": "调整岗位",
  "position.archived": "归档岗位",
  "company.initialized": "初始化公司",
  "department.created": "创建部门",
  "department.updated": "调整部门",
  "department.leader_changed": "任免负责人",
  "department.archived": "归档部门",
  "approval.policy_configured": "设置审批制度",
  "approval.submitted": "发起审批",
  "approval.decision": "处理审批",
  "approval.execution": "执行审批",
  "employment.reassigned": "调岗",
  "employment.ended": "离职",
  "employment.rehired": "重新入职",
  "employment.suspended": "停用",
  "employment.resumed": "恢复任职",
  "employment.handover": "管理交接",
  "company.reports_reassigned": "调整汇报关系",
};
const time = (t) => new Date(t).toLocaleString("zh-CN", { hour12: false });
const badge = (label, type = "") =>
  `<span class="badge ${type}">${esc(label)}</span>`;
const button = (op, label, cls = "", i = "") =>
  `<button type="button" data-do="${esc(op)}" class="${cls}" ${i && !label ? 'aria-label="' + esc(op === "logout" ? "退出登录" : op === "close" ? "关闭" : "刷新") + '"' : ""}>${i ? icon(i) : ""}${esc(label)}</button>`;
const tile = (i, c) => `<span class="tile c${c}">${icon(i)}</span>`;
const avatar = (name, c) =>
  `<span class="avatar c${c}">${esc(Array.from(name)[0])}</span>`;
const index = (rows) => new Map(rows.map((r) => [r.id, r]));
const empty = (label) => `<p class="empty">${esc(label)}</p>`;
const details = (rows) =>
  `<dl>${rows.map(([k, v]) => `<dt>${esc(k)}</dt><dd>${esc(v || "—")}</dd>`).join("")}</dl>`;
let token = "",
  page = "home",
  mode = "dept",
  offset = 0,
  summary,
  chart,
  policies,
  people,
  roles,
  jobs,
  depts,
  cache = [],
  timer,
  epoch = 0;
function notice(text) {
  toast.textContent = text;
  toast.hidden = false;
  clearTimeout(timer);
  timer = setTimeout(() => (toast.hidden = true), 3500);
}
async function api(path, body, version, key) {
  const headers = { Authorization: "Bearer " + token };
  if (body !== undefined) {
    headers["Content-Type"] = "application/json";
    headers["Idempotency-Key"] = key;
    if (version) headers["If-Match"] = String(version);
  }
  const res = await fetch("/v1/" + path, {
    method: body === undefined ? "GET" : "POST",
    headers,
    body: JSON.stringify(body),
    cache: "no-store",
    redirect: "error",
  });
  const data =
    res.status === 401
      ? { error: { code: "UNAUTHENTICATED" } }
      : await res.json();
  if (!res.ok) {
    const code = data.error?.code;
    const messages = {
      UNAUTHENTICATED: "令牌无效、已过期或被吊销",
      FORBIDDEN: "需要启用的人类所有者身份",
      APPROVAL_REQUIRED: "该操作需要审批，请刷新后重试",
      STALE_RESOURCE_VERSION: "数据已更新，请关闭窗口并刷新",
      ROOT_LEADER_CONFLICT: "已有根负责人，请指定直属上级",
      INVALID_ROOT_LEADER: "首位员工须在根部门任职",
      IDEMPOTENCY_KEY_CONFLICT: "该请求已使用，请先刷新核对执行结果",
    };
    throw Object.assign(
      new Error(messages[code] || "请求失败 · " + (code || res.status)),
      { code },
    );
  }
  return data;
}
function login(message = "") {
  token = "";
  page = "home";
  mode = "dept";
  offset = 0;
  epoch++;
  people = roles = jobs = depts = summary = chart = policies = null;
  cache = [];
  modal.close();
  modal.replaceChildren();
  app.innerHTML = `<div class="login"><section class="panel">${brand}<h1>登录管理台</h1><p class="sub">使用本机所有者令牌管理公司</p>
  <form data-form="login" autocomplete="off"><label>管理令牌<input required name="token" type="password" placeholder="粘贴所有者令牌" autocomplete="off"></label>
  <p class="error" role="alert">${esc(message)}</p><button class="primary">进入管理台</button></form>
  <p class="sub">刷新或关闭页面后需要重新登录。</p></section></div>`;
}
function shell() {
  const name = esc(summary.company_name);
  app.innerHTML = `<aside>${brand}<div class="company row">${tile("building", 0)}<div><b>${name}</b><small>公司工作区</small></div></div>
  <nav><small>工作台</small>${Object.entries(pages)
    .map(([k, v]) => button("page:" + k, v, page === k ? "active" : "", k))
    .join("")}</nav>
  <div class="row owner"><div class="identity">${avatar("管", 0)}<div><b>公司所有者</b><small>本地管理</small></div></div>${button("logout", "", "flat", "exit")}</div></aside>
  <div class="workspace"><header class="between"><div class="row"><span class="sub">${name}　/</span>${pages[page]}</div>
  <div class="row"><span class="online">服务在线</span>${button("refresh", "", "flat", "refresh")}</div></header>
  <div class="content" id="content"></div></div>`;
  if (summary.pending_approvals)
    app
      .querySelector('[data-do="page:check"]')
      .insertAdjacentHTML("beforeend", badge(summary.pending_approvals));
}
function prepare() {
  people = index(chart.agents);
  roles = index(chart.positions);
  jobs = index(chart.employments);
  depts = new Map();
  function walk(node, level = 0) {
    const d = node.department;
    depts.set(d.id, {
      ...d,
      level,
      color: level ? ((depts.size - 1) % 4) + 1 : 0,
    });
    node.children.forEach((child) => walk(child, level + 1));
  }
  walk(chart.department_tree);
}
function empName(id) {
  return people.get(jobs.get(id)?.agent_id)?.name || "—";
}
function person(id, lead = false) {
  const e = jobs.get(id);
  if (!e) return "";
  const n = empName(id);
  return `<button class="person" data-do="employee:${e.id}">${avatar(n, depts.get(e.department_id).color)}
  <span><b>${esc(n)}</b><small>${esc(roles.get(e.position_id)?.title)}${e.status === "suspended" ? " · 停用" : ""}</small></span>${lead ? icon("crown") : ""}</button>`;
}
function subtree(card, children, render) {
  if (!children.length) return card;
  return (
    card +
    `<div class="branches">${children.map((child) => `<div class="branch">${render(child)}</div>`).join("")}</div>`
  );
}
function deptNode(node) {
  const d = depts.get(node.department.id);
  const list = [...node.member_employment_ids].sort(
    (a, b) =>
      Number(b === d.leader_employment_id) -
        Number(a === d.leader_employment_id) ||
      empName(a).localeCompare(empName(b), "zh"),
  );
  const card = `<div class="unit"><div class="between"><div class="row">${tile(["building", "code", "box", "pen", "shield"][d.color], d.color)}<h3>${esc(d.name)}</h3></div><small>${node.active_count} 人</small></div>
  ${list.map((id) => person(id, id === d.leader_employment_id)).join("") || "<small>暂无成员</small>"}</div>`;
  return subtree(card, node.children, deptNode);
}
function managerNode(id) {
  const subs = chart.direct_reports[id].filter(
    (child) => jobs.get(child).status === "active",
  );
  return subtree(
    `<div class="unit">${person(id, id === chart.root_leader_id)}<small>${esc(depts.get(jobs.get(id).department_id).name)} · ${subs.length} 名直属下属</small></div>`,
    subs,
    managerNode,
  );
}
function graph() {
  const root = chart.department_tree;
  const view =
    mode === "dept"
      ? deptNode(root)
      : chart.root_leader_id
        ? managerNode(chart.root_leader_id)
        : empty("暂无在职员工");
  return `<section class="panel"><div class="cap between"><h2>组织架构</h2><div class="switch">${button("mode:dept", "部门视图", mode === "dept" ? "on" : "", "org")}${button("mode:manager", "汇报视图", mode === "manager" ? "on" : "", "user")}</div></div>
  <div class="chart"><div class="tree">${view}</div></div><div class="chart-foot"><span>${icon("crown")} ${mode === "dept" ? "部门负责人" : "根负责人"}</span><span>${mode === "dept" ? "人数按本部门在职员工统计" : "仅显示在职员工"} · 点击员工查看档案</span></div></section>`;
}
function head(title, info, buttons = "") {
  return `<div class="between title"><div><h1>${esc(title)}</h1><p class="sub">${esc(info)}</p></div><div class="row">${buttons}</div></div>`;
}
function dashboard() {
  const metrics = [
    ["user", "在职员工", summary.active_employees],
    ["org", "部门总数", summary.department_count],
    ["job", "岗位总数", summary.position_count],
    ["check", "待审批", summary.pending_approvals],
  ];
  const cards = metrics
    .map(
      ([k, label, n], i) =>
        `<button class="metric" data-do="page:${k}">${tile(k, i)}<span><small>${label}</small><b>${n}</b></span></button>`,
    )
    .join("");
  return (
    head(
      page === "home" ? summary.company_name : "组织架构",
      page === "home"
        ? "根负责人 · " +
            (summary.root_leader || "暂未任命") +
            "　 /　停用 " +
            summary.suspended_employees +
            " 人"
        : "切换视图查看部门归属和上下级关系",
      button("new:dept", "新建部门", "", "plus") +
        button("new:hire", "招聘员工", "primary", "plus"),
    ) +
    (page === "home" ? `<div class="metrics">${cards}</div>` : "") +
    graph()
  );
}

function table(headers, rows) {
  return `<div class="table"><table><thead><tr>${headers.map((h) => `<th>${h}</th>`).join("")}</tr></thead><tbody>${rows.map((row) => `<tr>${row.map((cell) => `<td>${cell}</td>`).join("")}</tr>`).join("")}</tbody></table></div>`;
}
function directory() {
  if (page === "job")
    return (
      head(
        "岗位管理",
        "岗位与职责",
        button("new:job", "新建岗位", "primary", "plus"),
      ) +
      `<section class="panel">${
        roles.size
          ? table(
              ["岗位", "职责", "在职人数"],
              [...roles.values()].map((r) => [
                esc(r.title),
                r.responsibilities.map(esc).join("<br>") || "—",
                [...jobs.values()].filter(
                  (e) => e.position_id === r.id && e.status === "active",
                ).length,
              ]),
            )
          : empty("请先创建岗位")
      }</section>`
    );
  return (
    head(
      "员工名册",
      "在职与停用员工",
      button("new:hire", "招聘员工", "primary", "plus"),
    ) +
    `<section class="panel"><div class="cap"><input type="search" aria-label="搜索员工" placeholder="搜索姓名、部门或岗位"></div>${
      jobs.size
        ? table(
            ["姓名", "部门", "岗位", "直属上级", "状态"],
            [...jobs.values()].map((e) => [
              person(e.id),
              esc(depts.get(e.department_id).name),
              esc(roles.get(e.position_id).title),
              esc(empName(e.manager_employment_id)),
              e.status === "active" ? badge("在职") : badge("停用", "off"),
            ]),
          )
        : empty("暂无员工")
    }</section>`
  );
}
const actionName = (a) => actions[a] || a;
const jsonView = (value) => `<pre>${esc(JSON.stringify(value, null, 2))}</pre>`;
function records() {
  const review = page === "check";
  const rows = cache
    .slice(0, 20)
    .map((r, i) =>
      review
        ? [
            esc(r.title),
            esc(actionName(r.action)),
            badge(
              status[r.status],
              ["pending", "approved"].includes(r.status)
                ? "wait"
                : r.status === "executed"
                  ? ""
                  : "off",
            ),
            time(r.created_at),
            button("review:" + r.id, "查看申请"),
          ]
        : [
            time(r.occurred_at),
            esc(actionName(r.action)),
            esc(r.target_type),
            button("audit:" + i, "查看详情"),
          ],
    );
  return (
    head(
      pages[page],
      review ? "审批通过后，需要单独执行才会生效。" : "按操作时间倒序排列",
    ) +
    `<section class="panel">${rows.length ? table(review ? ["申请标题", "操作", "状态", "提交时间", ""] : ["操作时间", "操作", "对象类型", ""], rows) : empty("暂无记录")}
 <div class="cap row">${offset ? button("prev", "上一页") : ""}第 ${offset / 20 + 1} 页${cache.length > 20 ? button("next", "下一页") : ""}</div></section>`
  );
}
function show(title, body) {
  modal.innerHTML = `<div class="cap between"><h2 id="modal-title">${esc(title)}</h2>${button("close", "", "flat", "close")}</div><div class="pad">${body}</div>`;
  modal.showModal();
}
function employee(id) {
  const e = jobs.get(id),
    a = people.get(e.agent_id);
  show(
    a.name,
    details([
      ["状态", e.status === "active" ? "在职" : "停用"],
      ["部门", depts.get(e.department_id).name],
      ["岗位", roles.get(e.position_id).title],
      ["直属上级", empName(e.manager_employment_id)],
      ["个人简介", a.biography],
      ["性格", a.personality],
    ]),
  );
}
const field = (key, label) =>
  `<label>${label}<input name="${key}" required></label>`;
const area = (key, label, required = false) =>
  `<label>${label}<textarea name="${key}" ${required ? "required" : ""}></textarea></label>`;
const select = (key, label, items, display) =>
  `<label>${label}<select required name="${key}">${Array.from(items, (r) => `<option value="${r.id}">${esc(display(r))}</option>`).join("")}</select></label>`;
const form = (kind, content, buttons, attrs = "") =>
  `<form data-form="${kind}" ${attrs}>${content}<p class="error" role="alert"></p><div class="row">${buttons}</div></form>`;
const submit = (label, op = "", primary = true) =>
  `<button name="op" value="${op}" class="${primary ? "primary" : ""}">${label}</button>`;
const createActions = {
  dept: "department.created",
  job: "position.created",
  hire: "agent.hired",
};
function create(kind) {
  const action = createActions[kind],
    review = policies.some((p) => p.action === action && p.required);
  let fields;
  const deptName = (d) => "　".repeat(d.level) + d.name;
  if (kind === "dept")
    fields =
      field("name", "部门名称") +
      select("parent_id", "上级部门", depts.values(), deptName) +
      area("description", "部门简介");
  if (kind === "job")
    fields =
      field("title", "岗位名称") +
      area("responsibilities", "岗位职责（每行一项）");
  if (kind === "hire") {
    if (!roles.size)
      return show(
        "请先创建岗位",
        button("new:job", "新建岗位", "primary", "plus"),
      );
    const managers = [...jobs.values()].filter((e) => e.status === "active");
    fields =
      field("name", "姓名") +
      select("position_id", "岗位", roles.values(), (r) => r.title) +
      select(
        "department_id",
        "任职部门",
        managers.length ? depts.values() : [chart.department_tree.department],
        (d) => d.name,
      ) +
      (managers.length
        ? select(
            "manager_employment_id",
            "直属上级",
            managers,
            (e) => empName(e.id) + " · " + roles.get(e.position_id).title,
          )
        : '<p class="sub">首位员工将担任根负责人。</p>') +
      area("biography", "个人简介") +
      area("personality", "性格");
  }
  show(
    actionName(action),
    form(
      kind,
      fields + (review ? area("reason", "申请理由", true) : ""),
      submit(review ? "提交审批" : actionName(action)),
    ),
  );
}
function reviewDialog(r) {
  const pending = r.status === "pending",
    approved = r.status === "approved";
  const buttons = pending
    ? submit("通过", "approve") +
      submit("驳回", "reject", false) +
      submit("撤回", "withdraw", false)
    : submit("执行", "execute") + submit("取消申请", "cancel", false);
  const assignment = r.payload.assignment;
  show(
    r.title,
    details([
      ["操作", actionName(r.action)],
      ["申请理由", r.reason],
      ["状态", status[r.status]],
      ["审批进度", r.step + " / " + r.total],
      ...(assignment
        ? [
            ["姓名", r.payload.name],
            ["部门", depts.get(assignment.department_id)?.name],
            ["岗位", roles.get(assignment.position_id)?.title],
            ["直属上级", empName(assignment.manager_employment_id)],
          ]
        : []),
    ]) +
      `<details ${assignment ? "" : "open"}><summary>申请内容</summary>${jsonView(r.payload)}</details><details><summary>审批记录</summary>${jsonView(r.events)}</details>` +
      (r.result ? jsonView(r.result) : "") +
      (pending || approved
        ? form(
            "decision",
            pending
              ? area("comment", "审批意见")
              : "<p>执行后将正式更改公司数据。</p>",
            buttons,
            `data-id="${r.id}" data-version="${r.version}"`,
          )
        : ""),
  );
}

function fail(error) {
  if (error.code === "UNAUTHENTICATED" || error.code === "FORBIDDEN")
    login(error.message);
  else notice(error.message);
}
async function refresh() {
  const current = ++epoch;
  try {
    const info = await api("company/overview");
    if (current !== epoch) return;
    const list =
      page === "check"
        ? "approvals"
        : page === "history"
          ? "audit-records"
          : null;
    const values = await Promise.all([
      api("org-chart"),
      api("approval-policies"),
      list ? api(list + "?limit=21&offset=" + offset) : [],
    ]);
    if (current !== epoch) return;
    summary = info;
    [chart, policies, cache] = values;
    prepare();
    shell();
    document.querySelector("#content").innerHTML = list
      ? records()
      : page === "job" || page === "user"
        ? directory()
        : dashboard();
  } catch (e) {
    if (current !== epoch) return;
    if (e.code === "COMPANY_NOT_INITIALIZED") {
      app.innerHTML = `<div class="login"><section class="panel">${brand}<h1>初始化公司</h1>${form("company", field("name", "公司名称") + field("root_name", "根部门名称"), submit("创建公司") + button("logout", "退出登录"))}</section></div>`;
    } else if (!summary) login(e.message);
    else fail(e);
  }
}
document.addEventListener("click", async (event) => {
  const el = event.target.closest("[data-do]");
  if (!el) return;
  const [op, id] = el.dataset.do.split(":");
  if (op === "logout") return login();
  if (op === "close") return modal.close();
  if (op === "new") return create(id);
  if (op === "employee") return employee(id);
  if (op === "mode") {
    mode = id;
    app.querySelector(".chart").parentElement.outerHTML = graph();
    return;
  }
  if (op === "audit")
    return show(actionName(cache[id].action), jsonView(cache[id]));
  if (op === "review") {
    const current = epoch;
    try {
      const r = await api("approvals/" + id);
      if (current === epoch) reviewDialog(r);
    } catch (e) {
      if (current === epoch) fail(e);
    }
    return;
  }
  if (op === "page") {
    page = id;
    offset = 0;
  }
  if (op === "prev") offset -= 20;
  if (op === "next") offset += 20;
  await refresh();
});
document.addEventListener("input", (event) => {
  const el = event.target;
  if (el.type === "search") {
    for (const row of app.querySelectorAll("tbody tr"))
      row.hidden = !row.textContent
        .toLowerCase()
        .includes(el.value.trim().toLowerCase());
  }
});
function request(f, values, op) {
  const { form: kind, id, version } = f.dataset;
  if (kind === "decision")
    return [
      "approvals/" + id + "/" + op,
      op === "execute" ? {} : { comment: values.comment || "" },
      version,
    ];
  if (kind === "company") return ["company", values];
  const { reason, ...payload } = values;
  let path;
  if (kind === "job") {
    path = "positions";
    payload.responsibilities = values.responsibilities
      .split("\n")
      .map((line) => line.trim())
      .filter(Boolean);
  } else if (kind === "dept") path = "departments";
  else {
    path = "agents";
    const { department_id, position_id, manager_employment_id, ...profile } =
      payload;
    return createRequest(
      kind,
      path,
      {
        ...profile,
        assignment: {
          department_id,
          position_id,
          manager_employment_id: manager_employment_id || null,
        },
      },
      reason,
    );
  }
  return createRequest(kind, path, payload, reason);
}
function createRequest(kind, path, payload, reason) {
  const action = createActions[kind];
  return reason === undefined
    ? [path, payload]
    : [
        "approvals",
        {
          title: actionName(action) + " · " + (payload.name || payload.title),
          action,
          reason,
          payload,
        },
      ];
}
document.addEventListener("submit", async (event) => {
  event.preventDefault();
  const f = event.target;
  if (f.ariaBusy === "true") return;
  const values = Object.fromEntries(new FormData(f));
  if (f.dataset.form === "login") {
    token = values.token.trim();
    f.reset();
    return refresh();
  }
  const current = epoch;
  const [path, body, version] = request(f, values, event.submitter.value);
  const fingerprint = JSON.stringify([path, body, version]);
  if (f.fingerprint !== fingerprint) {
    f.key = crypto.randomUUID();
    f.fingerprint = fingerprint;
  }
  f.ariaBusy = "true";
  for (const el of f.elements) el.disabled = true;
  try {
    const result = await api(path, body, version, f.key);
    if (current !== epoch) return;
    modal.close();
    if (path === "approvals") {
      page = "check";
      offset = 0;
    }
    notice(
      path === "approvals" ? "申请已提交" : status[result.status] || "已保存",
    );
    await refresh();
    if (
      f.dataset.form === "decision" &&
      token &&
      ["approved", "pending", "failed"].includes(result.status)
    )
      reviewDialog(result);
  } catch (e) {
    if (current !== epoch) return;
    if (e.code === "UNAUTHENTICATED" || e.code === "FORBIDDEN") fail(e);
    else f.querySelector(".error").textContent = e.message;
    f.ariaBusy = "false";
    for (const el of f.elements) el.disabled = false;
  }
});
login();
