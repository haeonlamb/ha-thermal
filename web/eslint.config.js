// Accessibility lint only (formatting and general lint are `deno fmt` / `deno lint`).
// eslint 9 is pinned because eslint-plugin-jsx-a11y 6.x supports eslint <= 9.
import tsParser from "@typescript-eslint/parser";
import jsxA11y from "eslint-plugin-jsx-a11y";

export default [
  {
    files: ["src/**/*.tsx"],
    languageOptions: {
      parser: tsParser,
      parserOptions: { ecmaFeatures: { jsx: true }, sourceType: "module" },
    },
    plugins: { "jsx-a11y": jsxA11y },
    settings: {
      "jsx-a11y": {
        // Preact uses `class`; map our small components to the elements they render.
        components: { Button: "button", Toggle: "button" },
        attributes: { for: ["htmlFor", "for"] },
      },
    },
    rules: {
      ...jsxA11y.flatConfigs.strict.rules,
    },
  },
];
