"use client";

import { useEffect, useRef, useState, type FormEvent } from "react";
import type { Lang } from "@/lib/i18n";
import { contact, draft } from "./model.mjs";
import { landing } from "@/components/site/landing";
import s from "./enterprise.module.css";

export function Contact({ lang }: { lang: Lang }) {
  const ja = lang === "ja";
  const [ready, setReady] = useState(false);
  useEffect(() => setReady(true), []);
  const [message, setMessage] = useState("");
  const [copyState, setCopyState] = useState<"idle" | "copied" | "manual">("idle");
  const preview = useRef<HTMLPreElement>(null);
  useEffect(() => {
    if (message) preview.current?.focus();
  }, [message]);
  const interest = ja
    ? ["導入パイロット", "運用サポート", "長期サポート（LTS）", "その他"]
    : ["Deployment pilot", "Ongoing support", "Long-term support (LTS)", "Other"];
  function prepare(e: FormEvent<HTMLFormElement>) {
    e.preventDefault();
    const data = new FormData(e.currentTarget);
    const field = (key: string) => String(data.get(key) ?? "").trim();
    const text = [
      field("topic"),
      field("workload"),
      field("company") && (ja ? "会社名　" : "Company — ") + field("company"),
      (ja ? "返信先　" : "Reply to — ") + field("email"),
      (ja ? "導入先　" : "Environment — ") + field("target"),
      field("slots") && (ja ? "同時実行数　" : "Peak sandboxes — ") + field("slots"),
    ]
      .filter(Boolean)
      .join("\n");
    setMessage(text);
    setCopyState("idle");
  }
  return (
    <div>
      <form
        className={s.form}
        method="post"
        autoComplete="on"
        onSubmit={prepare}
        onChange={() => setMessage("")}
      >
        <label>
          {ja ? "仕事用メールアドレス" : "Work email"}
          <input required type="email" name="email" autoComplete="email" maxLength={160} />
        </label>
        <label>
          {ja ? "会社名（任意）" : "Company (optional)"}
          <input name="company" autoComplete="organization" maxLength={100} />
        </label>
        <label>
          {ja ? "ご相談内容" : "Interested in"}
          <select name="topic">
            {interest.map((i) => (
              <option key={i}>{i}</option>
            ))}
          </select>
        </label>
        <label>
          {ja ? "導入先" : "Environment"}
          <select name="target">
            {[
              "AWS",
              ja ? "オンプレミス" : "On premises",
              ja ? "その他のクラウド" : "Other cloud",
              ja ? "未定" : "Unsure",
            ].map((i) => (
              <option key={i}>{i}</option>
            ))}
          </select>
        </label>
        <label className={s.wide}>
          {ja ? "同時実行数（任意）" : "Peak concurrent sandboxes (optional)"}
          <input name="slots" type="number" min="1" max="1000000" />
        </label>
        <label className={s.wide}>
          {ja ? "何を実行したいですか？" : "What do you want to run?"}
          <textarea
            name="workload"
            rows={3}
            required
            maxLength={600}
            onInput={(e) =>
              e.currentTarget.setCustomValidity(
                e.currentTarget.value.trim() ? "" : ja ? "内容を入力してください。" : "Describe a workload.",
              )
            }
          />
        </label>
        <small className={s.wide}>
          {ja
            ? "内容はこの端末で下書きになります。送信はメールアプリで行います。認証情報や機密情報は入力しないでください。"
            : "Prepare a draft on this device, then send it in your email app. Leave out credentials and confidential information."}
        </small>
        <button className={landing.primary} type="submit" disabled={!ready}>
          {ja ? "下書きを確認" : "Review draft"} →
        </button>
      </form>
      {message && (
        <div className={s.draft} role="region" aria-label={ja ? "下書き" : "Draft"}>
          <p role="status">
            {ja
              ? "まだ送信されていません。メールアプリで送信してください。"
              : "Your message is unsent. Open your email app to send it, or copy the text below."}
          </p>
          <pre ref={preview} tabIndex={-1} data-draft>
            {message}
          </pre>
          <div className={s.links}>
            <a className={landing.primary} href={draft("Kumoba Enterprise — " + message.split("\n")[0], message)}>
              {ja ? "メールを開く" : "Open email app"} ↗
            </a>
            <button
              type="button"
              onClick={async () => {
                try {
                  await navigator.clipboard.writeText(message);
                  setCopyState("copied");
                } catch {
                  const node = preview.current;
                  setCopyState("manual");
                  if (node) window.getSelection()?.selectAllChildren(node);
                }
              }}
            >
              {copyState === "copied" ? (ja ? "コピー済み" : "Copied") : ja ? "本文をコピー" : "Copy message"}
            </button>
          </div>
          {copyState === "manual" && (
            <small role="status">
              {ja ? "選択した本文を手動でコピーしてください。" : "Copy the selected text manually."}
            </small>
          )}
        </div>
      )}
      <p className={s.direct}>
        {ja ? "直接のお問い合わせ" : "Email us directly"}{" "}
        <a href={draft("Kumoba Enterprise", "")}>{contact}</a>
      </p>
    </div>
  );
}
