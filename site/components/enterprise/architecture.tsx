"use client";

import { useState } from "react";
import type { Lang } from "@/lib/i18n";
import { ArtworkDefs, Grid, Rack, Trace } from "./fleet-art";
import motion from "./motion.module.css";
import styles from "./enterprise.module.css";

const paths = [
  [
    "Agent API",
    "Your app calls the fleet API. The fleet uses mutual TLS and a host token to reach the selected worker host.",
    "アプリはフリートAPIを呼び出します。フリートは相互TLSとホストトークンを使って選択したホストに接続します。",
  ],
  [
    "Live view",
    "A signed, expiring link connects the browser to a separate preview listener. Keep the API private.",
    "有効期限付きの署名済みリンクでブラウザを専用のプレビューリスナーに接続します。APIは非公開のままです。",
  ],
  [
    "Egress",
    "Each VM uses the host proxy. Your network policy decides which destinations it can reach. A NAT gateway can give allowed traffic a fixed outbound IP.",
    "各VMはホストのプロキシを使用します。ネットワークポリシーで接続先を制限し、NATゲートウェイで送信元IPを固定できます。",
  ],
];

function Terminal({ browser }: { browser: boolean }) {
  return (
    <g transform="translate(103 205)">
      <path d="M-74 0 0 36 74 0V7L0 43-74 7Z" fill="var(--k-right)" stroke="var(--k-muted)" />
      <path d="M-74 0 0 -36 74 0 0 36Z" fill="var(--k-top)" stroke="var(--k-muted)" />
      <g transform="matrix(1 .5 -1 .5 0 -29)" fill="var(--k-muted)">
        {[0, 1, 2].map((i) => (
          <rect key={i} x="3" y={i * 9} width="54" height="6" rx="1" />
        ))}
        <rect x="18" y="32" width="25" height="16" rx="3" fill="var(--k-left)" />
      </g>
      <g transform="matrix(1 .5 0 1 -4 -38)">
        <rect y="-76" width="82" height="78" rx="6" fill="var(--k-right)" stroke="var(--k-accent)" strokeWidth="2" />
        {[10, 17, 24].map((x) => (
          <circle key={x} cx={x} cy="-66" r="2" fill="var(--k-accent)" />
        ))}
        {browser ? (
          <>
            <rect x="7" y="-56" width="68" height="50" rx="2" fill="var(--k-top)" />
            <path d="M13-13V-36H23V-13ZM30-13V-29H40V-13ZM47-13V-46H57V-13Z" fill="var(--k-accent)" />
          </>
        ) : (
          <path d="M11 -47l9 7-9 7 M27-32h15 M11-17h45" stroke="var(--k-accent)" strokeWidth="3" fill="none" />
        )}
      </g>
    </g>
  );
}

function Network({ route, ja }: { route: number; ja: boolean }) {
  const egress = route === 2;
  const endpoint = egress ? "NAT" : route === 1 ? "Browser" : "App";
  const relay = egress ? "Proxy" : route === 1 ? "Preview" : "Fleet API";
  return (
    <svg
      className={motion.art}
      viewBox="0 0 560 310"
      role="img"
      aria-label={egress ? "VM → Proxy → NAT" : endpoint + " → " + relay + " → VM"}
    >
      <ArtworkDefs id="network" />
      <Grid id="network" />
      <Trace key={route} d={egress ? "M453 211L280 124L106 211" : "M106 211L280 124L453 211"} />
      <g transform="translate(280 124) scale(.76)">
        <use href="#network-plate" />
        <use href="#network-blade" y="-34" />
        <path d="M-28-35 0-49 28-35 0-21Z" fill="none" stroke="var(--k-accent)" strokeWidth="3" />
        <circle cy="-35" r="5" fill="var(--k-accent)" />
      </g>
      {egress ? (
        <g transform="translate(105 211)">
          <use href="#network-plate" transform="scale(.72)" />
          <g transform="translate(0 -61)" stroke="var(--k-accent)" strokeWidth="2">
            <circle r="47" fill="var(--k-top)" />
            <ellipse rx="21" ry="47" fill="none" />
            <path d="M-47 0H47 M-40-24H40 M-40 24H40" />
          </g>
        </g>
      ) : (
        <Terminal browser={route === 1} />
      )}
      <g transform="translate(454 211) scale(.81)">
        <Rack id="network" />
      </g>
      <g fontFamily="var(--font-mono)" fontSize="16" fill="var(--k-muted)" textAnchor="middle">
        <text x="105" y="289">
          {endpoint}
        </text>
        <text x="280" y="38">
          {relay}
        </text>
        <text x="454" y="289">
          {ja ? "ゲストVM" : "Guest VM"}
        </text>
      </g>
    </svg>
  );
}

export function Architecture({ lang }: { lang: Lang }) {
  const [route, setRoute] = useState(0);
  const ja = lang === "ja";
  const labels = ja ? ["エージェントAPI", "ライブビュー", "外部通信"] : paths.map((p) => p[0]);
  return (
    <figure className={styles.network}>
      <Network route={route} ja={ja} />
      <figcaption>
        <h2>{ja ? "通信経路を確認する" : "Follow a connection"}</h2>
        <fieldset className={styles.tabs} aria-label={ja ? "通信経路" : "Connection type"}>
          {labels.map((label, i) => (
            <button key={label} type="button" aria-pressed={route === i} onClick={() => setRoute(i)}>
              {label}
            </button>
          ))}
        </fieldset>
        <p aria-live="polite">{paths[route][ja ? 2 : 1]}</p>
      </figcaption>
    </figure>
  );
}
