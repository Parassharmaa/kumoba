import type { BaseLayoutProps } from "fumadocs-ui/layouts/shared";
import { uiTranslations } from "fumadocs-ui/i18n";
import { i18n, type Lang, localePath } from "./i18n";
import { alternatives, solutions, pages, topicPath, translate } from "./field-pages";
import { release, repoUrl } from "./repo";

export const translations = i18n
  .translations()
  .extend(uiTranslations())
  .add({
    en: { displayName: "English" },
    ja: {
      displayName: "日本語",
      "Search(search trigger)": "検索",
      "Search(search dialog)": "検索",
      "No results found(search dialog)": "見つかりませんでした",
      "On this page(table of contents)": "目次",
      "No Headings(table of contents)": "見出しはありません",
      "Last updated on(page footer)": "最終更新",
      "Previous Page(pagination)": "前のページ",
      "Next Page(pagination)": "次のページ",
      "Copy Markdown(page actions)": "Markdownをコピー",
      "Copied Markdown(page actions)": "コピーしました",
      "Open(page actions)": "開く",
      "View as Markdown(page actions)": "Markdownで表示",
      "Open in GitHub(page actions)": "GitHubで開く",
      "Edit on GitHub(edit page)": "GitHubで編集",
      "Choose a language(language switcher)": "言語",
      "Toggle Theme(theme switcher)(aria-label)": "表示モードを切り替える",
      "Toggle Menu(home layout header)(aria-label)": "メニュー",
      "Open Search(search trigger)(aria-label)": "検索を開く",
      "Skip to Content(skip link)": "本文へ移動",
      "Page Not Found(404 not found page)": "ページが見つかりません",
      "Back to Home(404 not found page)": "ホームに戻る",
    },
  });

const copy = {
  en: { docs: "Docs", cli: "CLI", sdk: "SDK", api: "HTTP API", changelog: "Changelog", star: "Star on GitHub" },
  ja: {
    docs: "ドキュメント",
    cli: "CLI(英語)",
    sdk: "SDK(英語)",
    api: "HTTP API(英語)",
    changelog: "変更履歴(英語)",
    star: "GitHubでスター",
  },
} satisfies Record<Lang, Record<string, string>>;

export function baseOptions(lang: Lang): BaseLayoutProps {
  const t = copy[lang];
  return {
    nav: {
      url: localePath(lang, "/"),
      title: (
        <>
          <svg aria-hidden="true" width="22" height="22" viewBox="0 0 32 32">
            <rect x="3" y="3" width="26" height="26" rx="7" fill="var(--color-fd-primary)" />
            <rect x="9" y="9" width="14" height="14" rx="3" fill="none" stroke="var(--color-fd-primary-foreground)" strokeWidth="2.5" />
            <circle cx="16" cy="16" r="2.5" fill="var(--color-fd-primary-foreground)" />
          </svg>
          <span className="font-semibold tracking-tight">kumoba</span>
        </>
      ),
    },
    links: [
      { text: t.docs, url: localePath(lang, "/getting-started"), active: "none" },
      { text: t.cli, url: "/cli" },
      { text: t.sdk, url: "/typescript" },
      { text: t.api, url: "/http-api" },
      {
        type: "menu",
        text: lang === "ja" ? "活用例と比較" : "Explore",
        items: [
          ...[...solutions, ...alternatives].map((id) => ({
            text: translate(lang)(pages[id].title),
            url: topicPath(id, lang),
          })),
          { text: lang === "ja" ? "比較一覧" : "All comparisons", url: localePath(lang, "/compare") },
          { text: lang === "ja" ? "形式検証 (Verus)" : "Formal verification", url: localePath(lang, "/verification") },
        ],
      },
      { text: lang === "ja" ? "ホスト版" : "Hosted", url: localePath(lang, "/hosted") },
      { text: lang === "ja" ? "法人向け" : "Enterprise", url: localePath(lang, "/enterprise") },
      { text: `${release} · ${t.changelog}`, url: "/changelog", on: "menu" },
      {
        type: "button",
        text: t.star,
        url: repoUrl,
        external: true,
        secondary: true,
        icon: (
          <svg aria-hidden="true" width="14" height="14" viewBox="0 0 24 24" fill="currentColor">
            <path d="M12 2.5l2.9 6.1 6.6.8-4.9 4.6 1.3 6.5L12 17.3l-5.9 3.2 1.3-6.5L2.5 9.4l6.6-.8z" />
          </svg>
        ),
      },
    ],
  };
}
