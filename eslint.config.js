import { defineConfigWithVueTs, vueTsConfigs } from "@vue/eslint-config-typescript";
import prettier from "eslint-config-prettier";
import pluginVue from "eslint-plugin-vue";

export default defineConfigWithVueTs(
  {
    name: "app/files-to-lint",
    files: ["**/*.{ts,mts,tsx,vue}"],
  },
  {
    name: "app/files-to-ignore",
    ignores: ["**/dist/**", "**/node_modules/**", "**/src-tauri/**", "deepseek-harness/**"],
  },
  pluginVue.configs["flat/essential"],
  vueTsConfigs.recommended,
  prettier,
  {
    name: "app/rules",
    rules: {
      // Entry components (App.vue) are single-word by design.
      "vue/multi-word-component-names": "off",
      // The codebase is strict-TS but leans on `as` narrowing at template
      // boundaries; keep rare `any` visible as a warning instead of an error.
      "@typescript-eslint/no-explicit-any": "warn",
      "@typescript-eslint/no-unused-vars": [
        "warn",
        { argsIgnorePattern: "^_", varsIgnorePattern: "^_" },
      ],
    },
  },
);
