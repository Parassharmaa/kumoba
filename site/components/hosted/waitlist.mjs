export const REGIONS = ["tokyo", "us-east", "europe", "any"];
export const WORKLOADS = ["coding-agents", "desktop-browser", "code-ci", "exploring"];
export const CONCURRENCIES = ["1-5", "5-20", "20-100", "100+"];
export const LANGS = ["en", "ja"];

export const WAITLIST_EMAIL = "mail2paras.s@gmail.com";

const EMAIL_RE = /^[^\s@]+@[^\s@]+\.[^\s@]{2,}$/;

const regionSet = new Set(REGIONS);
const workloadSet = new Set(WORKLOADS);
const concurrencySet = new Set(CONCURRENCIES);
const langSet = new Set(LANGS);

function clean(value, max) {
  if (typeof value !== "string") return "";
  return value.replace(/[\r\n]+/g, " ").trim().slice(0, max);
}

function cleanMultiline(value, max) {
  if (typeof value !== "string") return "";
  return value.replace(/\r\n/g, "\n").trim().slice(0, max);
}

export function validateSubmission(raw) {
  if (!raw || typeof raw !== "object") {
    return { ok: false, error: "Invalid request body." };
  }
  const honeypot = clean(raw.website, 100);
  if (honeypot) {
    return { ok: true, spam: true };
  }

  const email = clean(raw.email, 160).toLowerCase();
  if (!EMAIL_RE.test(email)) {
    return { ok: false, error: "Enter a valid email address." };
  }

  const handle = clean(raw.handle, 100);
  const region = clean(raw.region, 32);
  const workload = clean(raw.workload, 32);
  const concurrency = clean(raw.concurrency, 16);
  const notes = cleanMultiline(raw.notes, 400);
  const lang = langSet.has(raw.lang) ? raw.lang : "en";

  if (!regionSet.has(region)) {
    return { ok: false, error: "Select a preferred region." };
  }
  if (!workloadSet.has(workload)) {
    return { ok: false, error: "Select a primary workload." };
  }
  if (!concurrencySet.has(concurrency)) {
    return { ok: false, error: "Select expected concurrency." };
  }

  return {
    ok: true,
    spam: false,
    entry: {
      email,
      handle,
      region,
      workload,
      concurrency,
      notes,
      lang,
      submittedAt: new Date().toISOString(),
    },
  };
}

export function formatSummaryLines(entry) {
  return [
    `Email: ${entry.email}`,
    entry.handle && `Company / GitHub: ${entry.handle}`,
    `Region: ${entry.region}`,
    `Workload: ${entry.workload}`,
    `Peak concurrency: ${entry.concurrency}`,
    `Language: ${entry.lang}`,
    entry.notes && `Notes: ${entry.notes}`,
  ].filter(Boolean);
}

export function formatWebhookPayload(entry) {
  const summary = ["New hosted kumoba waitlist signup", ...formatSummaryLines(entry)].join("\n");
  return {
    // Compatible with Discord (`content`), Slack (`text`), and generic JSON webhooks (`submission`).
    content: summary,
    text: summary,
    submission: entry,
  };
}

export function formatNotionPayload(databaseId, entry) {
  return {
    parent: { database_id: databaseId },
    properties: {
      Email: { title: [{ text: { content: entry.email } }] },
      Handle: { rich_text: entry.handle ? [{ text: { content: entry.handle } }] : [] },
      Region: { select: { name: entry.region } },
      Workload: { select: { name: entry.workload } },
      Concurrency: { select: { name: entry.concurrency } },
      Language: { select: { name: entry.lang } },
      Notes: { rich_text: entry.notes ? [{ text: { content: entry.notes } }] : [] },
      Submitted: { date: { start: entry.submittedAt } },
    },
  };
}

export function formatResendPayload(from, to, entry) {
  return {
    from,
    to: [to],
    reply_to: entry.email,
    subject: `Hosted kumoba waitlist: ${entry.region} · ${entry.concurrency} (${entry.email})`,
    text: formatSummaryLines(entry).join("\n"),
  };
}

export function waitlistMailto(entry) {
  const subject = `Hosted kumoba waitlist (${entry.region}, ${entry.concurrency})`;
  const body = formatSummaryLines(entry).join("\r\n");
  return (
    "mailto:" +
    WAITLIST_EMAIL +
    "?subject=" +
    encodeURIComponent(subject) +
    "&body=" +
    encodeURIComponent(body)
  );
}
