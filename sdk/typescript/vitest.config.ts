import { defineConfig } from "vitest/config";

export default defineConfig({
  server: { fs: { allow: [".", "../../crates/kumoba-view/viewer"] } },
  test: {
    projects: [
      { extends: true, test: { name: "node", include: ["test/*.test.ts"] } },
      {
        extends: true,
        test: { name: "browser", include: ["test/view/*.test.ts"], environment: "happy-dom" },
      },
    ],
  },
});
