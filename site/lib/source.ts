import { loader } from "fumadocs-core/source";
import { llms } from "fumadocs-core/source/llms";
import { metaSchema, pageSchema } from "fumadocs-core/source/schema";
import { defineDocs } from "fumadocs-mdx/macro";
import { i18n } from "./i18n";
import { siteUrl } from "./repo";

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
  renderPage: async (page) => `# ${page.data.title} (${siteUrl}${page.url})\n\n${await page.data.getText("processed")}`,
});
