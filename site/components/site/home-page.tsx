import type { Metadata } from "next";
import Link from "next/link";
import { FieldLinks } from "@/components/field/links";
import { landing } from "./landing";
import { Code } from "@/components/home/code";
import { InlineCode } from "@/components/home/inline-code";
import { SceneFigure } from "@/components/home/scene";
import { SceneMotion } from "@/components/home/scene-motion";
import { JsonLd } from "@/components/site/json-ld";
import { homeCopy, installCommand, macosInstall, quickstart, sdkSample } from "@/lib/home-copy";
import { i18n, type Lang, localePath } from "@/lib/i18n";
import { alternates, socialMetadata } from "@/lib/metadata";
import { softwareData } from "@/lib/structured-data";
import { release, repoUrl } from "@/lib/repo";

const projectLinks = [
  { label: "Install", items: [{ text: "install.sh", url: `${repoUrl}/blob/main/scripts/install.sh`, code: true }, { text: "Releases", url: `${repoUrl}/releases` }] },
  { label: "TypeScript", items: [{ text: "npm install kumoba", url: "https://www.npmjs.com/package/kumoba", code: true }] },
  {
    label: "Rust",
    items: [
      { text: "cargo install kumobad", url: "https://crates.io/crates/kumobad", code: true },
      { text: "cargo add kumoba", url: "https://crates.io/crates/kumoba", code: true },
      { text: "docs.rs", url: "https://docs.rs/kumoba" },
    ],
  },
  {
    label: "Project",
    items: [
      { text: "GitHub", url: repoUrl },
      { text: "Changelog", url: "/changelog" },
      { text: "Security", url: "/security" },
      { text: "Verification", url: "/verification" },
    ],
  },
];

export function homeMetadata(lang: Lang): Metadata {
  const copy = homeCopy[lang];
  return {
    title: { absolute: copy.title },
    description: copy.description,
    alternates: { canonical: localePath(lang, "/"), ...alternates("/", i18n.languages) },
    ...socialMetadata(lang, copy.title, copy.description, "/"),
  };
}

export function HomePage({ lang }: { lang: Lang }) {
  const copy = homeCopy[lang];
  const verificationUrl = localePath(lang, "/verification");
  return (
    <div className={landing.page}>
      <JsonLd data={softwareData(lang)} />
      <section className={landing.hero}>
        <div className="min-w-0">
          <div className="flex flex-wrap items-center gap-2">
            <Link
              href="/changelog"
              className={landing.badge}
            >
              <span aria-hidden="true" className={landing.dot} />
              {release} · {copy.badge}
            </Link>
            <Link
              href={verificationUrl}
              className={landing.badge}
            >
              <span aria-hidden="true" className={landing.dot} />
              {copy.verificationBadge} →
            </Link>
          </div>
          <h1 className={landing.title}>{copy.heading}</h1>
          <p className={landing.lead}>{copy.tagline}</p>
          <div className="mt-7 max-w-xl">
            <Code code={installCommand} lang="sh" />
          </div>
          <div className={landing.actions}>
            <Link href={copy.primary.url} className={landing.primary}>
              {copy.primary.text}
            </Link>
            <Link href={copy.secondary.url} className={landing.secondary}>
              {copy.secondary.text}
            </Link>
            <a href={repoUrl} className="k-button inline-flex min-h-11 items-center gap-2 rounded-xl border bg-fd-background px-5 text-[15px] font-semibold">
              <svg aria-hidden="true" width="16" height="16" viewBox="0 0 24 24" fill="currentColor">
                <path d="M12 2.5l2.9 6.1 6.6.8-4.9 4.6 1.3 6.5L12 17.3l-5.9 3.2 1.3-6.5L2.5 9.4l6.6-.8z" />
              </svg>
              {copy.star}
            </a>
          </div>
        </div>
        <SceneFigure name="lattice" label={copy.heroAlt} className="k-hero-figure" pad={40} />
      </section>

      <section aria-labelledby="demo" className="border-t py-10 lg:py-14">
        <h2 id="demo" className="text-2xl font-bold tracking-tight lg:text-3xl">{copy.demoTitle}</h2>
        <p className="mt-3 max-w-2xl text-[17px] leading-relaxed text-pretty text-fd-muted-foreground">{copy.demoBody}</p>
        <video
          className="mt-6 aspect-video w-full max-w-4xl rounded-xl border bg-fd-muted"
          src="/demo.mp4"
          aria-label={copy.demoLabel}
          autoPlay
          muted
          loop
          playsInline
          preload="metadata"
        />
      </section>

      {copy.sections.map((section, index) => (
        <section
          key={section.scene}
          aria-labelledby={`feature-${section.scene}`}
          className="grid items-center gap-6 border-t py-10 md:grid-cols-2 md:gap-12 lg:py-12"
        >
          <div className={`min-w-0 ${index % 2 === 1 ? "md:order-2" : ""}`}>
            <h2 id={`feature-${section.scene}`} className="text-2xl font-bold tracking-tight lg:text-3xl">
              {section.title}
            </h2>
            <p className="mt-3 max-w-md text-[17px] leading-relaxed text-pretty text-fd-muted-foreground">{section.body}</p>
            {section.scene === "strata" && (
              <Link href={localePath(lang, "/architecture")} className="mt-4 inline-block font-medium text-fd-primary hover:underline">
                {copy.architectureLink} →
              </Link>
            )}
            {section.scene === "boundary" && (
              <div className="mt-5">
                <Link href={verificationUrl} className={landing.secondary}>
                  {copy.verificationCta} →
                </Link>
              </div>
            )}
            {section.scene === "anywhere" && (
              <Link href={localePath(lang, "/enterprise")} className="mt-4 inline-block font-medium text-fd-primary hover:underline">
                {lang === "ja" ? "法人向けの導入支援と長期サポート" : "Enterprise deployment and long-term support"} →
              </Link>
            )}
          </div>
          <div className={`min-w-0 ${index % 2 === 1 ? "md:order-1" : ""}`}>
            <SceneFigure name={section.scene} label={section.alt} labels={copy.sceneLabels} />
          </div>
        </section>
      ))}

      <section aria-labelledby="code" className="grid gap-6 border-t py-14 lg:grid-cols-[minmax(0,0.8fr)_minmax(0,1.2fr)] lg:items-start lg:gap-14 lg:py-20">
        <div className="min-w-0">
          <h2 id="code" className="mb-4 text-2xl font-bold tracking-tight lg:text-3xl">{copy.codeTitle}</h2>
          <p className="leading-relaxed text-fd-muted-foreground">
            <InlineCode text={copy.codeBody} />
          </p>
          <p className="mt-4 flex flex-wrap gap-x-4 gap-y-1">
            {copy.codeLinks.map((link) => (
              <Link key={link.url} href={link.url} className="font-medium text-fd-primary underline underline-offset-4">
                {link.text}
              </Link>
            ))}
          </p>
        </div>
        <div className="min-w-0">
          <Code code={sdkSample} lang="ts" title="sandbox.ts" />
        </div>
      </section>

      <section aria-labelledby="quickstart" className="border-t py-14 lg:py-20">
        <h2 id="quickstart" className="mb-6 text-2xl font-bold tracking-tight lg:text-3xl">{copy.quickstartTitle}</h2>
        <div className="max-w-3xl">
          <Code code={quickstart} lang="sh" title="Terminal" />
          <p className="mt-5 leading-relaxed text-fd-muted-foreground">
            {copy.macos} <code className="rounded-md border bg-fd-muted px-1.5 py-0.5 font-mono text-[0.875em] break-words text-fd-foreground">{macosInstall}</code>
          </p>
          <p className="mt-2 leading-relaxed text-fd-muted-foreground">
            {copy.guide.before}
            <Link href={copy.guide.url} className="font-medium text-fd-primary underline underline-offset-4">
              {copy.guide.link}
            </Link>
            {copy.guide.after}
          </p>
          <dl className="mt-8 divide-y rounded-xl border text-[15px]">
            {projectLinks.map((row) => (
              <div key={row.label} className="grid grid-cols-[7rem_1fr] gap-3 px-4 py-3">
                <dt className="font-medium">{row.label}</dt>
                <dd className="flex flex-wrap gap-x-3 gap-y-1">
                  {row.items.map((item) => (
                    <a key={item.url} href={item.url} className={item.code ? "font-mono text-[13px] text-fd-primary underline underline-offset-4" : "text-fd-primary underline underline-offset-4"}>
                      {item.text}
                    </a>
                  ))}
                </dd>
              </div>
            ))}
          </dl>
        </div>
      </section>

      <FieldLinks lang={lang} />

      <footer className="border-t py-10 text-center text-sm text-fd-muted-foreground">
        <p>{copy.footer}</p>
        <p className="mt-1">kumoba contributors</p>
      </footer>
      <SceneMotion />
    </div>
  );
}
