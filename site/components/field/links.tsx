import Link from "next/link";
import { alternatives, solutions, topicPath, pages, translate, type Topic } from "@/lib/field-pages";
import type { Lang } from "@/lib/i18n";
import s from "./field.module.css";

export function FieldLinks({ lang, current }: { lang: Lang; current?: Topic }) {
  const t = translate(lang);
  return (
    <section id="explore" className={s.explore} aria-label={t(["Explore Kumoba", "Kumobaを知る"])}>
      {[
        { key: "solutions", heading: t(["Use cases", "活用例"]), set: solutions },
        { key: "alternatives", heading: t(["Comparisons", "製品比較"]), set: alternatives },
      ].map(({ key, heading, set }) => (
        <div key={key}>
          <h2>{heading}</h2>
          {set
            .filter((id) => id !== current)
            .map((id) => (
              <Link key={id} href={topicPath(id, lang)}>
                <span>
                  {t(pages[id].title)}
                  <small>{t(pages[id].link)}</small>
                </span>
                <span aria-hidden>→</span>
              </Link>
            ))}
        </div>
      ))}
    </section>
  );
}
