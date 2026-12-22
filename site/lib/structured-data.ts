import { homeCopy } from "./home-copy";
import type { Lang } from "./i18n";
import { localePath } from "./i18n";
import { plainText } from "./metadata";
import { repoUrl, siteUrl, version } from "./repo";

type StructuredPage = {
  headings: { id: string; content: string }[];
  contents: { heading?: string; content: string }[];
};

export function softwareData(lang: Lang) {
  const copy = homeCopy[lang];
  return {
    "@context": "https://schema.org",
    "@type": "SoftwareApplication",
    name: "kumoba",
    alternateName: ["kumobad", "kumoba sandbox"],
    url: `${siteUrl}${localePath(lang, "/")}`,
    description: copy.description,
    inLanguage: lang,
    applicationCategory: "DeveloperApplication",
    applicationSubCategory: "Sandbox runtime for AI agents",
    operatingSystem: "macOS (Apple silicon), Linux (KVM)",
    softwareVersion: version,
    license: "https://www.apache.org/licenses/LICENSE-2.0",
    isAccessibleForFree: true,
    offers: { "@type": "Offer", price: "0", priceCurrency: "USD" },
    downloadUrl: `${siteUrl}/install.sh`,
    installUrl: `${siteUrl}${localePath(lang, "/getting-started")}`,
    keywords:
      "AI agent sandbox, microVM, formally verified VMM, Verus, Hypervisor.framework, code execution, computer use, agent desktop, self-hosted sandbox, E2B alternative, coding agent sandbox, KVM, Apple silicon",
    sameAs: [repoUrl, "https://www.npmjs.com/package/kumoba", "https://crates.io/crates/kumoba"],
  };
}

export function faqData(page: StructuredPage, url: string) {
  const questions = page.headings
    .map((heading) => ({
      name: heading.content,
      text: page.contents
        .filter((block) => block.heading === heading.id)
        .map((block) => plainText(block.content))
        .filter(Boolean)
        .join(" "),
    }))
    .filter((question) => /[?？]$/.test(question.name) && question.text && !question.text.includes("|"));
  return {
    "@context": "https://schema.org",
    "@type": "FAQPage",
    url: `${siteUrl}${url}`,
    mainEntity: questions.map((question) => ({
      "@type": "Question",
      name: question.name,
      acceptedAnswer: { "@type": "Answer", text: question.text },
    })),
  };
}

export function serializeJsonLd(data: object): string {
  return JSON.stringify(data).replace(/</g, "\\u003c");
}
