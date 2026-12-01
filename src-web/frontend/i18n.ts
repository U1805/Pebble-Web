import upstreamI18n from "../../src/lib/i18n";

const settingsUpdateFailed = {
  en: "Failed to update setting",
  zh: "更新失败",
} as const;

const browserWorkflows = {
  en: {
    connections: { mcpDesc: "Let MCP apps connect through a private socket on the Pebble Web server. You approve each app and choose access for each account.", pairLead: "An app using the Pebble Web server’s local MCP bridge asked to connect. Approve only a connection you just set up: a program can choose its own name. Choose its access for each account; manage it later in Settings → Connections.", setupHelp: "Run this command on the service host, or inside its container as the service user. For a remote MCP client, forward stdio to that command over SSH or docker exec -i. Keep Pebble Web running.", pairSameUser: "The name is self-reported. A connection can also be used by other programs running as the Pebble Web service user on its host or in its container.", trust: "Approve a connection you just configured in this authenticated page. Grants apply to programs running as the service user; the app name and program paths help you recognize the request. Connected apps work within your account grants, and you review and send drafts in Pebble." },
    notify: { aiCloud: "Cloud endpoints process mail with that provider; local endpoints use the Pebble Web server’s network environment.", quietDesc: "During quiet hours, notifications wait in the digest. Times use the service time zone.", proactiveDesc: "The service prepares briefings, reply reminders, deadlines and follow-ups while it is running. They appear in the assistant panel; system notifications use an open, authorized browser page. Times use the service time zone." },
    agent: { statusIdle: "Watching your mail on this Pebble Web server", setupDesc: "Set up a model to search synced mail on this server, summarise threads and prepare replies. Local models run in the Pebble Web server's network environment." },
    assistantSettings: { modelDesc: "Use an OpenAI-compatible service in the cloud or on this Pebble Web server (Ollama, LM Studio). Follow-ups, reply reminders and briefings use shared rules. Enable model-assisted notification decisions in each account’s notification settings.", privacyLocal: "This endpoint runs on the Pebble Web server. Model requests stay on that server." },
    web: {
      settingsUpdateFailed: settingsUpdateFailed.en,
      startupFailed: "Service startup failed. Check the service logs and restart.",
      startupUnavailable: "Could not reach the service. Check that it is running, then reload this page.",
    },
    startup: { migratingHint: "The service is upgrading your mail data. This page will open when it is ready." },
    login: { signIn: "Sign in to access your mail", password: "Password", submit: "Sign in", signingIn: "Signing in…" },
    folderManagement: {
      pop3Local: "POP3 folders and moves are stored on this Pebble Web server.",
      localOnly: "On this server",
      moveHint: "Choose another folder in this account. Moves stay within mailbox folders or within this server's local folders.",
    },
    attachmentViewer: {
      saveAll: "Save all as ZIP…",
      savingAll: "Preparing attachment download…",
      saveSummary: "{{saved}} included in ZIP · {{failed}} failed. Repeated filenames have numbered suffixes.",
    },
    sendControls: {
      policy: "The Pebble Web service sends queued mail while it is running. Closing this browser page keeps scheduled sends active. After a service restart, overdue and interrupted sends are held for your review.",
      queued: "Scheduled on this server. Manage it in Settings → General → Scheduled sends.",
    },
    mailArchive: {
      localOnly: "Imported mail is stored with this Pebble Web server, separately from connected mailboxes. Reading, flags, moves and deletion operate on this server's archive. Archives remain available when an account is removed.",
      chooseFiles: "Upload EML / MBOX files…",
      confirmImport: "Import these uploaded files into this server's local archive? Valid messages commit independently; completed imports are kept when an operation fails or is cancelled. Re-import skips identical MIME bytes. Your original files stay unchanged.",
    },
  },
  zh: {
    connections: { mcpDesc: "MCP 应用通过 Pebble Web 服务器上的私有 socket 连接。你逐个确认应用，并为各账户选择访问范围。", pairLead: "使用 Pebble Web 服务器本地 MCP 桥的应用请求连接。请确认这是你刚配置的连接，应用名称由程序自行声明。为各账户选择访问范围，之后可在设置 → 连接中调整。", setupHelp: "在服务主机上运行此命令；容器部署时使用服务用户在容器内运行。远程 MCP 客户端可通过 SSH 或 docker exec -i 转发 stdio。Pebble Web 服务需要持续运行。", pairSameUser: "应用名称由程序自行声明。服务主机或容器内，以 Pebble Web 服务用户运行的其他程序也可以使用这项连接。", trust: "在已登录页面确认刚配置的连接。授权适用于以服务用户运行的程序，应用名称和程序路径用于帮助辨认请求。应用按账户授权访问，草稿由你在 Pebble 中检查并发送。" },
    notify: { aiCloud: "云端接口由对应服务商处理邮件；本地接口使用 Pebble Web 服务器的网络环境。", quietDesc: "静默时段内，通知保留在摘要中。时段使用服务所在时区。", proactiveDesc: "服务运行期间持续生成简报、待回复提醒、截止提醒和跟进动态，内容保存在助手面板中；系统通知由已打开且获授权的浏览器页面显示。时间使用服务所在时区。" },
    agent: { statusIdle: "在此 Pebble Web 服务器关注你的邮件", setupDesc: "配置模型后，可以搜索此服务器上已同步的邮件、总结会话并起草回复。本地模型运行在 Pebble Web 服务器的网络环境中。" },
    assistantSettings: { modelDesc: "支持云端或此 Pebble Web 服务器上的 OpenAI 兼容服务（如 Ollama、LM Studio）。跟进、待回复提醒和简报按共享规则运行，模型辅助判断可在各账户的通知设置中启用。", privacyLocal: "此接口运行在 Pebble Web 服务器上，模型请求在该服务器内处理。" },
    web: {
      settingsUpdateFailed: settingsUpdateFailed.zh,
      startupFailed: "服务启动失败，请查看服务日志并重启。",
      startupUnavailable: "暂时无法连接服务，请确认服务已运行后重新加载页面。",
    },
    startup: { migratingHint: "服务正在升级邮件数据，完成后页面会自动打开。" },
    login: { signIn: "登录以访问邮件", password: "密码", submit: "登录", signingIn: "正在登录…" },
    folderManagement: {
      pop3Local: "POP3 文件夹和移动操作保存在此 Pebble Web 服务器。",
      localOnly: "保存在此服务器",
      moveHint: "请选择此账户中的其他文件夹。邮箱文件夹之间、此服务器的本地文件夹之间均可移动。",
    },
    attachmentViewer: {
      saveAll: "全部保存为 ZIP…",
      savingAll: "正在准备附件下载…",
      saveSummary: "ZIP 包含 {{saved}} 个附件 · {{failed}} 个失败，重名文件使用编号后缀。",
    },
    sendControls: {
      policy: "Pebble Web 服务运行期间执行待发送任务。关闭浏览器页面后，定时发送继续运行。服务重启时，过期和中断的任务进入待复核状态。",
      queued: "已在此服务器安排发送，可在设置 → 常规 → 定时发送中管理。",
    },
    mailArchive: {
      localOnly: "导入邮件保存在此 Pebble Web 服务器，与已连接邮箱分别存储。阅读、标记、移动和删除操作作用于服务器上的存档；移除关联账户后，存档继续保留。",
      chooseFiles: "上传 EML / MBOX 文件…",
      confirmImport: "将已上传文件导入此服务器的本地存档？有效邮件逐封提交，失败或取消时保留已完成的导入。重复导入会跳过相同 MIME 内容，原始文件保持原样。",
    },
  },
} as const;

for (const language of ["en", "zh"] as const) {
  upstreamI18n.addResourceBundle(
    language,
    "translation",
    {
      ...browserWorkflows[language],
      settings: { autostartFailed: settingsUpdateFailed[language] },
    },
    true,
    true,
  );
}

export default upstreamI18n;
