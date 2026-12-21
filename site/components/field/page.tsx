import type { Metadata } from "next";
import Link from "next/link";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { Code } from "@/components/home/code";
import { SceneFigure } from "@/components/home/scene";
import { SceneMotion } from "@/components/home/scene-motion";
import { landing } from "@/components/site/landing";
import { type Alternative, type Solution, type Topic, translate, pages, topicPath } from "@/lib/field-pages";
import { type Lang, localePath, i18n } from "@/lib/i18n";
import { alternates, socialMetadata } from "@/lib/metadata";

import { comparisons } from "./comparisons";
import { guides } from "./solutions";
import { Capacity, Order, Policy, Ownership } from "./interactive";
import { FieldLinks } from "./links";
import s from "./field.module.css";

const scripts: Record<Solution, string> = {
  "self-hosted-ai-sandbox": "self-hosted.sh",
  "private-ai-agents": "private-agent.sh",
  "browser-automation": "browser-qa.sh",
};

function sourceName(url: string) {
  const path = new URL(url).pathname;
  if (path.endsWith("README.md")) return "Embed";
  const slug = path.slice(path.lastIndexOf("/") + 1);
  return slug
    .split("-")
    .map(
      (word) =>
        ({ sdk: "SDK", cli: "CLI", typescript: "TypeScript", own: "Own", from: "from", v0: "v0" })[word] ??
        word.charAt(0).toUpperCase() + word.slice(1),
    )
    .join(" ");
}

export function fieldMetadata(id: Topic, lang: Lang): Metadata {
  const t = translate(lang);
  const path = topicPath(id);
  const title = t(pages[id].title);
  const description = t(pages[id].summary);
  return {
    title,
    description,
    alternates: { canonical: topicPath(id, lang), ...alternates(path, i18n.languages) },
    ...socialMetadata(lang, title, description, path),
  };
}

function Compare({ id, lang }: { id: Alternative; lang: Lang }) {
  const t = translate(lang);
  const { name, ours, theirs, rows, note, experiment, caution } = comparisons[id];
  return (
    <>
      <section className={s.section} id="fit">
        <div className={s.pair}>
          <div>
            <h2>{t(["Choose Kumoba if…", "Kumobaが向く場合"])}</h2>
            <p>{t(ours)}</p>
          </div>
          <div>
            <h2>{t([`Choose ${name} if…`, `${name}が向く場合`])}</h2>
            <p>{t(theirs)}</p>
          </div>
        </div>
      </section>
      <section className={s.section} id="features">
        <h2>{t(["Compare the details", "機能を比較する"])}</h2>
        <p>{t(note)}</p>
        <p className={s.date}>
          {t(["Reviewed 21 December 2026", "2026年12月21日確認"])} · Kumoba v0.22.0 ·{" "}
          {t(["Vendor documentation linked in each row", "各項目から公式資料を参照できます"])}
        </p>
        <table className={s.matrix} aria-label={t(pages[id].title)}>
          <thead>
            <tr>
              <th scope="col">{t(["Decision", "比較項目"])}</th>
              <th scope="col">Kumoba</th>
              <th scope="col">
                {name}
                {id === "daytona" ? " v2" : ""}
              </th>
            </tr>
          </thead>
          <tbody>
            {rows.map((row) => (
              <tr key={row.guide + row.topic[0]}>
                <th scope="row">{t(row.topic)}</th>
                <td>
                  <b>Kumoba</b>
                  {t(row.kumoba)}
                  <div>
                    <Link aria-label={`Kumoba · ${t(row.topic)}`} href={localePath(lang, row.guide)}>
                      {t(["Guide", "ガイド"])} →
                    </Link>
                  </div>
                </td>
                <td>
                  <b>{name}</b>
                  {t(row.other)}
                  <div>
                    {row.sources.map((src) => (
                      <a key={src} href={src} aria-label={`${name} · ${t(row.topic)} · ${sourceName(src)}`}>
                        {sourceName(src)} ↗
                      </a>
                    ))}
                  </div>
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </section>
      <section className={s.section}>
        <div className={s.pair}>
          <div>
            <h2>{t(["Before switching", "移行前の注意点"])}</h2>
            <p>{t(caution)}</p>
            <p>
              {t([
                "Kumoba is in alpha. Pin the release and test upgrades on disposable data. Recreate environments from source instead of moving VM memory between vendors.",
                "Kumobaはアルファ版です。バージョンを固定し、使い捨てデータで更新を検証してください。異なる製品間ではVMのメモリを移さず、ソースから環境を再構築します。",
              ])}
            </p>
          </div>
          <div>
            <h2>{t(["Run a fair trial", "同じ条件で試す"])}</h2>
            <p>{t(experiment)}</p>
            <p>
              {t([
                "Include host uptime, saved state, traffic and engineering time in the cost per completed job.",
                "完了したジョブあたりの費用に、ホスト稼働時間、保存データ、通信量、運用工数を含めます。",
              ])}
            </p>
            <Link href={localePath(lang, "/enterprise/aws")}>
              {t(["Model your AWS costs", "AWSの費用を試算"])} →
            </Link>
          </div>
        </div>
      </section>
    </>
  );
}

function Guide({ id, lang }: { id: Solution; lang: Lang }) {
  const t = translate(lang);
  const guide = guides[id];
  const filename = scripts[id];
  const code = readFileSync(join(process.cwd(), "examples", filename), "utf8").trim();
  return (
    <>
      <section id="workflow" className={s.section}>
        <div className={s.pair}>
          <div>
            <h2>{t(guide.section)}</h2>
            <p>{t(guide.lead)}</p>
            {id === "private-ai-agents" && <Policy lang={lang} />}
            {id === "browser-automation" && <Order lang={lang} />}
            {id === "self-hosted-ai-sandbox" && <Capacity lang={lang} />}
          </div>
          <ol className={s.steps}>
            {guide.steps.map(([heading, detail]) => (
              <li key={heading[0]}>
                <h3>{t(heading)}</h3>
                <p>{t(detail)}</p>
              </li>
            ))}
          </ol>
        </div>
      </section>
      <section id="example" className={s.section}>
        <h2>{t(guide.exercise)}</h2>
        <p>
          {t(guide.intro)}{" "}
          <Link href={localePath(lang, "/getting-started")}>{t(["Set up Kumoba", "初期設定"])} →</Link>
        </p>
        <div className={s.code}>
          <Code title={filename} code={code} lang="sh" />
        </div>
        <p>{t(guide.after)}</p>
      </section>
      <section className={s.section}>
        <h2>{t(["Before you roll it out", "導入前の確認"])}</h2>
        <div className={s.columns}>
          {guide.limits.map(([title, body], i) => {
            const [path, label] = guide.docs[i];
            return (
              <div key={title[0]}>
                <h3>{t(title)}</h3>
                <p>{t(body)}</p>
                <Link href={path === "/guide/mcp" ? path : localePath(lang, path)}>{t(label)} →</Link>
              </div>
            );
          })}
        </div>
      </section>
    </>
  );
}

export function FieldPage({ id, lang }: { id: Topic; lang: Lang }) {
  const t = translate(lang);
  const comparison = id === "e2b" || id === "daytona";
  const path = localePath(lang, comparison ? "/compare" : "/#explore");
  return (
    <div className={`${landing.page} ${s.page}`}>
      <section className={landing.hero}>
        <div className="min-w-0">
          <Link href={path} className={landing.badge}>
            <span aria-hidden className={landing.dot} />
            {comparison ? t(["All comparisons", "比較一覧"]) : t(["Use cases", "活用例"])}
          </Link>
          <h1 className={landing.title}>{t(pages[id].title)}</h1>
          <p className={landing.lead}>{t(pages[id].summary)}</p>
          <div className={landing.actions}>
            <a className={landing.primary} href={comparison ? "#features" : "#example"}>
              {comparison ? t(["Compare features", "機能を比較"]) : t(["Run the example", "実行例を見る"])}
            </a>
            <Link
              className={landing.secondary}
              href={localePath(lang, comparison ? "/getting-started" : "/enterprise#contact")}
            >
              {comparison ? t(["Try Kumoba", "Kumobaを試す"]) : t(["Discuss a pilot", "導入について相談"])}
            </Link>
          </div>
        </div>
        {comparison ? (
          <Ownership lang={lang} product={id} key={id} />
        ) : (
          <SceneFigure
            name={guides[id].scene}
            label={t(guides[id].alt)}
            labels={lang === "ja" ? { desktop: "ゲスト画面", browser: "ブラウザ" } : {}}
            pad={34}
          />
        )}
      </section>
      {comparison ? <Compare id={id} lang={lang} /> : <Guide id={id} lang={lang} />}
      <FieldLinks current={id} lang={lang} />
      {!comparison && <SceneMotion />}
    </div>
  );
}
