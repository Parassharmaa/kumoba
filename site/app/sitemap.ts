import type { MetadataRoute } from "next";
import { i18n, localePath } from "@/lib/i18n";
import { alternatives, solutions, topicPath } from "@/lib/field-pages";
import { siteUrl } from "@/lib/repo";
import { source } from "@/lib/source";

export const dynamic = "force-static";

function languages(slugs: string[], shared = false): Record<string, string> {
  const path = slugs.length === 0 ? "/" : `/${slugs.join("/")}`;
  const entries = i18n.languages
    .filter((lang) => shared || slugs.length === 0 || source.getPage(slugs, lang) !== undefined)
    .map((lang) => [lang, `${siteUrl}${localePath(lang, path)}`]);
  if (entries.length < 2) return {};
  return Object.fromEntries([...entries, ["x-default", `${siteUrl}${path}`]]);
}

export default function sitemap(): MetadataRoute.Sitemap {
  const pages = source.getLanguages().flatMap(({ pages }) => pages);
  const newest = pages.reduce<Date | undefined>((latest, page) => {
    const modified = page.data.lastModified;
    return modified && (!latest || modified > latest) ? modified : latest;
  }, undefined);
  const home = i18n.languages.map((lang) => ({
    url: `${siteUrl}${localePath(lang, "/")}`,
    lastModified: newest,
    priority: 1,
    alternates: { languages: languages([]) },
  }));
  const docs = pages.map((page) => ({
    url: `${siteUrl}${page.url}`,
    lastModified: page.data.lastModified,
    alternates: { languages: languages(page.slugs) },
  }));
  const paths = ["/hosted", "/enterprise", "/enterprise/aws", ...[...alternatives, ...solutions].map((id) => topicPath(id))];
  const landing = paths.flatMap((path) =>
    i18n.languages.map((lang) => ({
      url: siteUrl + localePath(lang, path),
      alternates: { languages: languages(path.slice(1).split("/"), true) },
    })),
  );
  return [...home, ...landing, ...docs];
}
