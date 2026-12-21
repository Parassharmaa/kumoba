import { loader } from "fumadocs-core/source";
import { llms } from "fumadocs-core/source/llms";
import { metaSchema, pageSchema } from "fumadocs-core/source/schema";
import { defineDocs } from "fumadocs-mdx/macro";
import { i18n } from "./i18n";
import { siteUrl, version } from "./repo";

export const docs = defineDocs({
  dir: "content/docs",
  docs: {
    schema: pageSchema,
    async: false,
    lastModified: true,
    postprocess: {
      includeProcessedMarkdown: true,
    },
  },
  meta: {
    schema: metaSchema,
  },
});

export const source = loader({
  baseUrl: "/",
  i18n,
  source: docs.toFumadocsSource(),
});

export const docsLlms = llms(source, {
  renderPage: async (page) => {
    // Check the content before a deployment adapter relocates Next's static output.
    const markdown = await page.data.getText("processed");
    if ((page.url === "/guide/upgrade" || page.url === "/ja/guide/upgrade") &&
        !markdown.includes(`KUMOBA_VERSION=${version} bash`)) {
      throw new Error(`${page.url} must pin the current workspace version ${version}`);
    }
    if (page.url === "/changelog" && !markdown.includes(`## [${version}] - `)) {
      throw new Error(`The rendered changelog is missing release ${version}`);
    }
    return `# ${page.data.title} (${siteUrl}${page.url})\n\n${markdown}`;
  },
});
