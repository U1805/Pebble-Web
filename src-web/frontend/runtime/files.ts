import type { InvokeArgs } from "./args";
import { API_BASE, authHeaders, postCommand, webHttpError } from "./http";

interface DownloadTicket {
  id: string;
  filename: string;
}
interface AttachmentSaveResult {
  attachment_id: string;
  filename: string;
  saved_path: string | null;
  error: string | null;
}
interface ArchiveReport {
  processed: number;
  imported: number;
  duplicates: number;
  failed: number;
  cancelled: boolean;
  errors: string[];
}

/** A download ticket names a generated file; authorization stays in the header. */
async function downloadFile(ticket: DownloadTicket): Promise<string> {
  const response = await fetch(`${API_BASE}/files/${encodeURIComponent(ticket.id)}`, {
    headers: authHeaders(false),
  });
  if (!response.ok) throw await webHttpError(response);
  const blob = await response.blob();
  const url = URL.createObjectURL(blob);
  try {
    const anchor = document.createElement("a");
    anchor.href = url;
    anchor.download = ticket.filename;
    document.body.appendChild(anchor);
    try {
      anchor.click();
    } finally {
      anchor.remove();
    }
  } finally {
    setTimeout(() => URL.revokeObjectURL(url), 1000);
  }
  return ticket.filename;
}

export async function saveAllAttachmentsWeb(args?: InvokeArgs): Promise<AttachmentSaveResult[]> {
  const prepared = await postCommand<{
    results: AttachmentSaveResult[];
    download: DownloadTicket | null;
  }>("save_all_attachments", args);
  if (prepared.download) await downloadFile(prepared.download);
  return prepared.results;
}

function chooseArchiveFiles(): Promise<File[] | null> {
  return new Promise((resolve) => {
    const input = document.createElement("input");
    input.type = "file";
    input.accept = ".eml,.mbox";
    input.multiple = true;
    input.hidden = true;
    const finish = (files: File[] | null) => {
      input.remove();
      resolve(files);
    };
    input.addEventListener("change", () => {
      const files = Array.from(input.files ?? []);
      finish(files.length ? files : null);
    }, { once: true });
    input.addEventListener("cancel", () => finish(null), { once: true });
    document.body.appendChild(input);
    input.click();
  });
}

export async function chooseArchiveFilesWeb(): Promise<unknown> {
  const files = await chooseArchiveFiles();
  if (!files) return null;
  const form = new FormData();
  for (const file of files) form.append("files", file, file.name);
  const response = await fetch(`${API_BASE}/mail-archive/upload`, {
    method: "POST",
    headers: authHeaders(false),
    body: form,
  });
  if (!response.ok) throw await webHttpError(response);
  return response.json();
}

export async function exportArchiveWeb(args?: InvokeArgs): Promise<ArchiveReport> {
  const prepared = await postCommand<{
    report: ArchiveReport;
    download: DownloadTicket | null;
  }>("mail_archive_export", args);
  if (prepared.download) await downloadFile(prepared.download);
  return prepared.report;
}

export async function saveArchiveAttachmentWeb(args?: InvokeArgs): Promise<string> {
  const prepared = await postCommand<{
    filename: string;
    download: DownloadTicket;
  }>("mail_archive_save_attachment", args);
  await downloadFile(prepared.download);
  return prepared.filename;
}
