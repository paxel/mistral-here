// The strict TypeScript lint config of the standard (paxel/gates configs/ts): typescript-eslint's
// strictTypeChecked and stylisticTypeChecked with type information, over JavaScript that
// tsconfig.json type-checks (allowJs, checkJs). There is no build step: the page scripts are
// served as they are written.
import eslint from "@eslint/js";
import eslintConfigPrettier from "eslint-config-prettier";
import tseslint from "typescript-eslint";
import { defineConfig } from "eslint/config";

export default defineConfig(
  {
    // Third-party bundles, generated files and build output are not ours to lint.
    ignores: ["node_modules/", "target/", "coverage/", "site-dist/", "fuzz/", ".mistral_here/"],
  },
  eslint.configs.recommended,
  tseslint.configs.strictTypeChecked,
  tseslint.configs.stylisticTypeChecked,
  {
    languageOptions: {
      parserOptions: {
        projectService: true,
        tsconfigRootDir: import.meta.dirname,
      },
    },
    rules: {
      // The standard's config turns this off for TypeScript files, where the compiler reports
      // an unknown name. With checkJs the compiler does the same for these JavaScript files
      // (TS2304), from the declarations in types/ instead of a second list of globals here.
      "no-undef": "off",
    },
  },
  {
    // The documentation site's script is a classic script, not a module.
    files: ["site/assets/*.js"],
    languageOptions: { sourceType: "script" },
  },
  eslintConfigPrettier,
);
