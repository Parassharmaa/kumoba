import { defineConfig } from "fumadocs-mdx/config";
import { remarkAlerts } from "./lib/remark-alerts";
import { remarkHeadingLinks } from "./lib/remark-heading-links";
import { repoContent } from "./lib/repo-content";

export default defineConfig({
  plugins: [repoContent()],
  mdxOptions: {
    remarkPlugins: (plugins) => [remarkAlerts, remarkHeadingLinks, ...plugins],
    rehypeCodeOptions: {
      themes: { light: "github-light-default", dark: "github-dark-default" },
    },
  },
});
