import assert from "node:assert/strict";
import test from "node:test";
import {
  formatNotionPayload,
  formatResendPayload,
  formatWebhookPayload,
  validateSubmission,
  waitlistMailto,
} from "./waitlist.mjs";

test("validates a well-formed waitlist submission", () => {
  const result = validateSubmission({
    email: " Dev@Example.com ",
    handle: "@octocat",
    region: "tokyo",
    workload: "desktop-browser",
    concurrency: "5-20",
    notes: "Running browser QA agents.",
    lang: "ja",
    website: "",
  });

  assert.equal(result.ok, true);
  assert.equal(result.spam, false);
  assert.equal(result.entry.email, "dev@example.com");
  assert.equal(result.entry.handle, "@octocat");
  assert.equal(result.entry.region, "tokyo");
  assert.equal(result.entry.lang, "ja");
});

test("silently flags honeypot submissions as spam", () => {
  const result = validateSubmission({
    email: "bot@example.com",
    region: "tokyo",
    workload: "coding-agents",
    concurrency: "1-5",
    website: "https://spam.example",
  });

  assert.equal(result.ok, true);
  assert.equal(result.spam, true);
});

test("rejects invalid email and unknown enum values", () => {
  assert.equal(
    validateSubmission({ email: "not-an-email", region: "tokyo", workload: "coding-agents", concurrency: "1-5" }).ok,
    false,
  );
  assert.equal(
    validateSubmission({ email: "a@b.co", region: "mars", workload: "coding-agents", concurrency: "1-5" }).ok,
    false,
  );
  assert.equal(
    validateSubmission({ email: "a@b.co", region: "tokyo", workload: "unknown", concurrency: "1-5" }).ok,
    false,
  );
});

test("formats webhook, Notion, Resend, and mailto payloads", () => {
  const { entry } = validateSubmission({
    email: "team@example.com",
    handle: "Acme",
    region: "us-east",
    workload: "coding-agents",
    concurrency: "20-100",
    notes: "Parallel CI sandboxes",
    lang: "en",
  });

  const webhook = formatWebhookPayload(entry);
  assert.match(webhook.content, /team@example\.com/);
  assert.equal(webhook.submission.region, "us-east");

  const notion = formatNotionPayload("db_123", entry);
  assert.equal(notion.parent.database_id, "db_123");
  assert.equal(notion.properties.Region.select.name, "us-east");

  const resend = formatResendPayload("waitlist@kumoba.dev", "owner@kumoba.dev", entry);
  assert.equal(resend.reply_to, "team@example.com");
  assert.match(resend.subject, /us-east/);

  const href = waitlistMailto(entry);
  assert.match(href, /^mailto:/);
  assert.match(href, /team%40example\.com/);
});
