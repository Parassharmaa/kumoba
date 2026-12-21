"use client";

import { useState } from "react";
import type { Lang } from "@/lib/i18n";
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

function Rack({ x, y, active }: { x: number; y: number; active: boolean }) {
  return (
    <g
      transform={`translate(${x} ${y})`}
      stroke={active ? "var(--k-accent)" : "var(--k-muted)"}
      strokeWidth="1.2"
      strokeLinejoin="round"
    >
      {[0, 1, 2].map((i) => (
        <g key={i} transform={`translate(0 ${-i * 23})`}>
          <path d="M-56 0 0 28 56 0 0 -28Z" fill={active && i === 2 ? "var(--k-glow)" : "var(--k-top)"} />
          <path d="M-56 0 0 28V45L-56 17Z" fill="var(--k-left)" />
          <path d="M56 0 0 28V45L56 17Z" fill="var(--k-right)" />
          <path d="M-46 13l17 8.5 M13 30l4 -2 M21 26l4 -2" strokeWidth="3" />
        </g>
      ))}
    </g>
  );
}

export function Architecture({ lang }: { lang: Lang }) {
  const [route, setRoute] = useState(0);
  const ja = lang === "ja";
  const labels = ja ? ["エージェントAPI", "ライブビュー", "外部通信"] : paths.map((p) => p[0]);
  const lines = [
    "M44 42H128V92H250V165L111 235",
    "M456 42H372V92H250V165V235",
    "M389 235V165L458 130V90H475V42",
  ];
  return (
    <figure className={styles.map}>
      <svg
        viewBox="0 0 500 316"
        role="img"
        aria-label={
          ja ? "自社ネットワーク内のフリートと3台のVMホスト" : "Fleet and three VM hosts inside your network"
        }
      >
        <rect
          x="10"
          y="65"
          width="480"
          height="241"
          rx="18"
          stroke="var(--k-muted)"
          strokeDasharray="4 5"
          fill="var(--k-top)"
          fillOpacity=".24"
        />
        <g fill="var(--k-muted)" fontSize="14" fontFamily="var(--font-mono)">
          <text x="44" y="30" textAnchor="middle">
            App
          </text>
          <text x="475" y="30" textAnchor="end">
            {route === 2 ? "NAT" : "Browser"}
          </text>
          <text x="28" y="100">
            {ja ? "自社環境" : "VPC / LAN"}
          </text>
        </g>
        <g stroke="var(--k-line)" strokeWidth="2" fill="none">
          <path d="M111 235 250 165 389 235 M250 122V235" />
          {lines.map(
            (d, i) => (i === 0 || i === route || (route === 0 && i === 1)) && <path key={d} d={d} />,
          )}
          <path d={lines[route]} stroke="var(--k-accent)" strokeWidth="3" />
          <path
            d={lines[route]}
            className={styles.flow}
            stroke="var(--k-glow)"
            strokeWidth="4"
            strokeDasharray="5 24"
          />
        </g>
        <rect
          x="178"
          y="88"
          width="144"
          height="46"
          rx="8"
          fill="var(--color-fd-background)"
          stroke="var(--k-accent)"
          strokeWidth="1.5"
        />
        <text
          x="250"
          y="116"
          textAnchor="middle"
          fill="var(--k-fg)"
          fontSize="16"
          fontFamily="var(--font-mono)"
        >
          kumobad fleet
        </text>
        {[111, 250, 389].map((x, i) => (
          <g key={x}>
            <Rack x={x} y={225} active={route === i} />
            <text
              x={x}
              y="293"
              textAnchor="middle"
              fill="var(--k-fg)"
              fontSize="14"
              fontFamily="var(--font-mono)"
            >
              KVM 0{i + 1}
            </text>
          </g>
        ))}
      </svg>
      <div className={styles.tabs} role="group" aria-label={ja ? "通信経路" : "Trace a connection"}>
        {labels.map((label, i) => (
          <button type="button" key={i} aria-pressed={route === i} onClick={() => setRoute(i)}>
            {label}
          </button>
        ))}
      </div>
      <figcaption aria-live="polite">{paths[route][ja ? 2 : 1]}</figcaption>
    </figure>
  );
}
