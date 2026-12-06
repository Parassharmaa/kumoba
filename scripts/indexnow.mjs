import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname } from "node:path";

const site = "https://kumoba.dev";
const key = "a9fc1b22a2196ad12a8f612fb98c4787";
const statePath = process.argv[2] ?? ".indexnow/sitemap.json";

const sitemap = await fetch(`${site}/sitemap.xml`);
if (!sitemap.ok) throw new Error(`${site}/sitemap.xml answered ${sitemap.status}`);
const current = Object.fromEntries(
  [...(await sitemap.text()).matchAll(/<url>([\s\S]*?)<\/url>/g)].map(([, entry]) => [
    entry.match(/<loc>([^<]+)<\/loc>/)[1],
    entry.match(/<lastmod>([^<]+)<\/lastmod>/)?.[1] ?? "",
  ]),
);
const previous = existsSync(statePath) ? JSON.parse(readFileSync(statePath, "utf8")) : {};
const changed = [
  ...Object.keys(current).filter((url) => current[url] !== previous[url]),
  ...Object.keys(previous).filter((url) => !(url in current)),
];

if (changed.length > 0) {
  const response = await fetch("https://api.indexnow.org/indexnow", {
    method: "POST",
    headers: { "Content-Type": "application/json; charset=utf-8" },
    body: JSON.stringify({
      host: new URL(site).host,
      key,
      keyLocation: `${site}/${key}.txt`,
      urlList: changed,
    }),
  });
  if (!response.ok) throw new Error(`IndexNow answered ${response.status}: ${await response.text()}`);
}

mkdirSync(dirname(statePath), { recursive: true });
writeFileSync(statePath, JSON.stringify(current));
console.log(`submitted ${changed.length} of ${Object.keys(current).length} URLs`);
for (const url of changed) console.log(url);
