"use client";

import { useState } from "react";
import { translate, type Alternative } from "@/lib/field-pages";
import type { Lang } from "@/lib/i18n";
import { ArtworkDefs, Grid, Rack, Trace } from "@/components/enterprise/fleet-art";
import s from "./field.module.css";

export function Ownership({ lang, product }: { lang: Lang; product: Alternative }) {
  const t = translate(lang);
  const [selected, setSelected] = useState(product === "e2b" ? 2 : 1);
  const e2b = product === "e2b";
  const name = e2b ? "E2B" : "Daytona";
  const choices = e2b ? ["Kumoba", "E2B Cloud", "BYOC", "Embed"] : ["Kumoba", "Daytona", "BYOC"];
  const yours = t(["Your host", "自社環境"]);
  const api = selected === 0 || selected === 3 ? yours : name;
  const vm = selected === 1 ? name : selected === 2 && e2b ? t(["Your cloud", "自社クラウド"]) : yours;
  const details = [
    t([
      "Run both the fleet endpoint and VM hosts in your environment.",
      "フリートのエンドポイントもVMホストも自社環境に配置します。",
    ]),
    t([
      "The provider operates the API and hosts the sandboxes.",
      "サービス事業者がAPIと実行基盤を運用します。",
    ]),
    e2b
      ? t([
          "E2B manages the cluster in your account. Control traffic reaches E2B.",
          "自社クラウドのクラスターはE2Bが管理し、制御通信はE2Bに届きます。",
        ])
      : t([
          "Enroll hosts in your own region. They connect to the Daytona platform.",
          "自社リージョンにホストを登録し、Daytonaに接続します。",
        ]),
    t(["Run the E2B stack together on a single KVM node.", "E2Bの構成要素を1台のKVMノード上で動かします。"]),
  ];
  return (
    <figure>
      <svg className={s.graph} viewBox="0 0 544 230" role="img" aria-label={`API: ${api}, VM: ${vm}`}>
        <ArtworkDefs id="ownership" />
        <Grid id="ownership" />
        {selected === 3 && (
          <rect
            x="35"
            y="8"
            width="474"
            height="215"
            rx="24"
            stroke="var(--k-muted)"
            strokeDasharray="6 6"
            fill="none"
          />
        )}
        <Trace d="M130 124H414" />
        {selected === 2 && <path d="M272 20V200" stroke="var(--k-muted)" strokeDasharray="4 5" />}
        {[
          { kind: "API", owner: api },
          { kind: "VM", owner: vm },
        ].map(({ kind, owner }, i) => (
          <g key={kind} transform={`translate(${i ? 414 : 130} 124)`}>
            <g transform="scale(.76)">
              {i === 0 ? (
                <>
                  <use href="#ownership-plate" />
                  <use href="#ownership-blade" y="-34" />
                  <use href="#ownership-blade" y="-58" />
                  <path d="M-23 -57 0-69 23-57 0-45Z" stroke="var(--k-top)" fill="none" strokeWidth="3" />
                </>
              ) : (
                <Rack id="ownership" />
              )}
            </g>
            <text y="77" textAnchor="middle" fontSize="15" fontFamily="var(--font-mono)" fill="var(--k-fg)">
              {kind} · {owner}
            </text>
          </g>
        ))}
      </svg>
      <fieldset className={s.tabs} aria-label={t(["Deployment model", "導入形態"])}>
        {choices.map((label, i) => (
          <button type="button" key={label} aria-pressed={selected === i} onClick={() => setSelected(i)}>
            {label}
          </button>
        ))}
      </fieldset>
      <figcaption aria-live="polite" className={s.caption}>
        {details[selected]}
      </figcaption>
    </figure>
  );
}

export function Policy({ lang }: { lang: Lang }) {
  const t = translate(lang);
  const [policy, setPolicy] = useState("allowlist");
  return (
    <div className={s.demo}>
      <fieldset className={s.tabs} aria-label={t(["Example policy", "ポリシーの例"])}>
        {["blocked", "allowlist", "open"].map((p) => (
          <button key={p} type="button" aria-pressed={policy === p} onClick={() => setPolicy(p)}>
            {p}
          </button>
        ))}
      </fieldset>
      <div aria-live="polite">
        {["api.github.com:443", "example.com:443", "169.254.169.254:80"].map((host, i) => {
          const allowed = i !== 2 && (policy === "open" || (policy === "allowlist" && i === 0));
          return (
            <div className={s.result} key={host}>
              <code>{host}</code>
              <b data-ok={allowed}>{allowed ? t(["Allow", "許可"]) : t(["Deny", "拒否"])}</b>
            </div>
          );
        })}
      </div>
      <small>
        {t([
          "Illustration only. The allowlist names api.github.com. The third address is cloud metadata, always blocked.",
          "通信の例です。許可リストはapi.github.comのみです。3番目は常に拒否されるクラウドメタデータのアドレスです。",
        ])}
      </small>
    </div>
  );
}

export function Order({ lang }: { lang: Lang }) {
  const t = translate(lang);
  const [order, setOrder] = useState("QA-42");
  const [status, setStatus] = useState("WAITING");
  return (
    <div className={s.demo}>
      <form
        onSubmit={(e) => {
          e.preventDefault();
          const value = order.trim();
          setStatus(!value ? "REQUIRED" : value === "QA-42" ? "READY" : "UNKNOWN");
        }}
      >
        <label htmlFor="order">{t(["Order ID", "注文ID"])}</label>
        <div className={s.input}>
          <input
            id="order"
            autoComplete="off"
            maxLength={40}
            value={order}
            onChange={(e) => {
              setOrder(e.target.value);
              setStatus("WAITING");
            }}
          />
          <button type="submit" id="lookup">
            {t(["Look up", "検索"])}
          </button>
        </div>
        <div className={s.result}>
          <span>{t(["Observed result", "実行結果"])}</span>
          <output id="result">
            {status}
          </output>
        </div>
      </form>
      <small>
        {t([
          "Local example with one fictional order. It sends no requests.",
          "架空の注文を1件だけ使うローカルの例です。通信は行いません。",
        ])}
      </small>
    </div>
  );
}

export function Capacity({ lang }: { lang: Lang }) {
  const t = translate(lang);
  const [jobs, setJobs] = useState(12);
  const [slots, setSlots] = useState(5);
  const count = Math.ceil(jobs / slots);
  return (
    <div className={s.demo}>
      <label className={s.range}>
        {t(["Concurrent jobs", "同時実行ジョブ数"])} <b>{jobs}</b>
        <input type="range" min="1" max="64" value={jobs} onChange={(e) => setJobs(Number(e.target.value))} />
      </label>
      <label className={s.range}>
        {t(["Measured slots per host", "1台あたりの実測した実行枠"])} <b>{slots}</b>
        <input
          type="range"
          min="1"
          max="32"
          value={slots}
          onChange={(e) => setSlots(Number(e.target.value))}
        />
      </label>
      <div className={s.result} aria-live="polite">
        <span>{t(["Minimum hosts", "最小ホスト数"])}</span>
        <output>{count}</output>
      </div>
      <small>
        {t([
          "Assumes one slot per job and identical hosts. To keep enough capacity after one host fails, provision at least " +
            (count + 1) +
            " hosts.",
          "1ジョブに1枠を割り当て、全ホストを同じ構成とします。1台停止しても容量を維持するには、少なくとも" +
            (count + 1) +
            "台必要です。",
        ])}
      </small>
    </div>
  );
}
