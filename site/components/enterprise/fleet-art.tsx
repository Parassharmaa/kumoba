import type { Lang } from "@/lib/i18n";
import s from "./motion.module.css";

// The reusable rack has its origin at the centre of its base. A compressed
// vertical projection leaves room to separate the layers as a guest wakes up.
export function ArtworkDefs({ id }: { id: string }) {
  return (
    <defs>
      <linearGradient id={id + "-lid"} x2="0.85" y2="1">
        <stop stopColor="#2a2a2f" />
        <stop offset="1" stopColor="#161619" />
      </linearGradient>
      <linearGradient id={id + "-left"} x2="1" y2="1">
        <stop stopColor="#f07250" />
        <stop offset=".7" stopColor="#c94422" />
        <stop offset="1" stopColor="#a83518" />
      </linearGradient>
      <linearGradient id={id + "-right"} x2="0.6" y2="1">
        <stop stopColor="#eb5e38" />
        <stop offset=".68" stopColor="#b3391a" />
        <stop offset="1" stopColor="#8c2b12" />
      </linearGradient>
      <radialGradient id={id + "-halo"}>
        <stop stopColor="var(--k-glow)" stopOpacity=".42" />
        <stop offset="1" stopColor="var(--k-glow)" stopOpacity="0" />
      </radialGradient>
      <pattern id={id + "-grid"} width="88" height="44" patternUnits="userSpaceOnUse">
        <path d="M0 0 88 44M0 44 88 0" fill="none" stroke="var(--k-line)" strokeWidth=".8" />
      </pattern>
      <radialGradient id={id + "-fade"}>
        <stop stopColor="white" />
        <stop offset="1" stopColor="white" stopOpacity="0" />
      </radialGradient>
      <mask id={id + "-mask"}>
        <rect width="100%" height="100%" fill={`url(#${id}-fade)`} />
      </mask>
      <g id={id + "-plate"} stroke="var(--k-line)" strokeWidth="1" strokeLinejoin="round">
        <path d="M-90 0v15q0 4 6 7l76 38q8 4 16 0l76-38q6-3 6-7V0" fill="var(--k-right)" />
        <path d="M-90 0v15q0 4 6 7l76 38q5 2 8 2V38Z" fill="var(--k-left)" stroke="none" />
        <path d="M-84-5 -9-43q9-4 18 0L84-5q12 6 0 12L9 44q-9 4-18 0L-84 7q-12-6 0-12" fill="var(--k-top)" />
      </g>
      <g id={id + "-blade"} strokeLinejoin="round">
        <path d="M-80 0v13q0 6 6 9l66 33q8 4 16 0l66-33q6-3 6-9V0" fill="#18181b" stroke="#2e2e34" />
        <path d="M-80 0v13q0 6 6 9l66 33q4 2 8 2V32Z" fill="#222226" />
        <path
          d="M-74-5 -9-38q9-4 18 0L74-5q12 6 0 12L9 40q-9 4-18 0L-74 7q-12-6 0-12"
          fill={`url(#${id}-lid)`}
          stroke="#3a3a42"
          strokeWidth="1.3"
        />
        <path d="M-62 20l17 8.5" stroke="#52525b" strokeWidth="2" strokeLinecap="round" />
        <g transform="matrix(1 -.5 0 1 0 50)" fill="var(--k-accent)">
          <circle cx="46" r="2.3" />
          <circle cx="55" r="2.3" />
          <circle cx="64" r="2.3" />
        </g>
      </g>
      <g id={id + "-cube"} strokeWidth="1.3" strokeLinejoin="round" stroke="var(--k-top)">
        <path d="M-54 0 0-27 54 0 0 27Z" fill="#f27c5a" />
        <path d="M-54 0 0 27V87L-54 60Z" fill={`url(#${id}-left)`} />
        <path d="M54 0 0 27V87L54 60Z" fill={`url(#${id}-right)`} />
        <path d="M-54 60 0 33 54 60 M0 33V-27" stroke="white" strokeOpacity=".22" fill="none" />
      </g>
    </defs>
  );
}

export function Rack({ id, main = false }: { id: string; main?: boolean }) {
  return (
    <>
      <use href={"#" + id + "-plate"} />
      {[0, 1, ...(main ? [2] : [])].map((i) => (
        <use key={i} href={"#" + id + "-blade"} y={-34 - i * 22} />
      ))}
      <g transform={main ? "translate(0 -78)" : "translate(0 -56)"}>
        <ellipse rx="88" ry="43" fill={`url(#${id}-halo)`} className={s.light} />
        <g className={s.lift}>
          <use
            href={"#" + id + "-cube"}
            transform={main ? "translate(0 -111)" : "translate(0 -68) scale(.62)"}
          />
        </g>
      </g>
    </>
  );
}

export function Grid({ id }: { id: string }) {
  return <rect width="100%" height="100%" fill={`url(#${id}-grid)`} mask={`url(#${id}-mask)`} />;
}

export function Trace({ d, delay = 0 }: { d: string; delay?: number }) {
  return (
    <g fill="none" strokeLinecap="round">
      <path d={d} stroke="var(--k-accent)" strokeOpacity=".55" strokeWidth="1.6" />
      <path
        d={d}
        pathLength="100"
        stroke="var(--k-glow)"
        strokeWidth="6"
        strokeDasharray="5 95"
        className={s.packet}
        style={{ animationDelay: delay + "s" }}
      />
    </g>
  );
}

export function FleetArt({ lang }: { lang: Lang }) {
  const id = "fleet";
  return (
    <svg
      className={s.art}
      viewBox="0 0 680 416"
      role="img"
      aria-label={
        lang === "ja"
          ? "フリートから4台のホストに処理を振り分ける様子"
          : "A fleet dispatches work to four sandbox hosts"
      }
    >
      <ArtworkDefs id={id} />
      <Grid id={id} />
      {[
        [124, 143],
        [556, 143],
        [124, 348],
        [556, 348],
      ].map(([x, y], i) => (
        <g key={`${x}-${y}`}>
          {[-8, 8].map((offset) => (
            <path
              key={offset}
              d={`M340 ${245 + offset} L${x} ${y + offset}`}
              stroke="var(--k-muted)"
              strokeOpacity=".44"
              fill="none"
            />
          ))}
          <Trace d={`M340 245 L${x} ${y}`} delay={-i * 0.6} />
          <g transform={`translate(${x} ${y}) scale(.71)`}>
            <Rack id={id} />
          </g>
        </g>
      ))}
      <g transform="translate(340 245)">
        <Rack id={id} main />
      </g>
    </svg>
  );
}
