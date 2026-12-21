import type { Metadata } from "next";
import { i18n, type Lang, localePath } from "./i18n";

export function alternates(path: string, langs: readonly Lang[]): Metadata["alternates"] {
  const languages: Record<string, string> = {};
  for (const lang of langs) languages[lang] = localePath(lang, path);
  if (langs.includes(i18n.defaultLanguage)) languages["x-default"] = localePath(i18n.defaultLanguage, path);
  return langs.length > 1 ? { languages } : undefined;
}

export function plainText(text: string): string {
  return text
    .replace(/\[([^\]]+)\]\([^)]*\)/g, "$1")
    .replace(/[`*]/g, "")
    .replace(/\s+/g, " ")
    .trim();
}

export function summarize(text: string | undefined, fallback: string): string {
  const clean = plainText(text ?? "");
  if (!clean) return fallback;
  if (clean.length <= 160) return clean;
  const cut = clean.slice(0, 157);
  return `${cut.slice(0, cut.lastIndexOf(" ") > 100 ? cut.lastIndexOf(" ") : 157)}...`;
}

export const ogImage = { url: "/og.png", width: 1200, height: 630, alt: "kumoba: fast sandboxes for AI agents" };

export function socialMetadata(lang: Lang, title: string, description: string, path: string, image = ogImage): Pick<Metadata, "openGraph" | "twitter"> {
  const url = localePath(lang, path);
  return {
    openGraph: { type: "website", siteName: "kumoba", title, description, url, locale: lang === "ja" ? "ja_JP" : "en_US", images: [image] },
    twitter: { card: "summary_large_image", title, description, images: [image.url] },
  };
}
