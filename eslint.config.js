import tsParser from "@typescript-eslint/parser";
import tsPlugin from "@typescript-eslint/eslint-plugin";
import reactHooks from "eslint-plugin-react-hooks";
import globals from "globals";

// tsconfig's bun types declare Node's and Bun's globals for every file, so TypeScript accepts them in
// browser code; this list is what refuses them.
const nonBrowserGlobals = [...new Set([...Object.keys(globals.node), ...Object.keys(globals.bunBuiltin)])]
  .filter((name) => !(name in globals.browser))
  .map((name) => ({ name, message: "The web app runs in the browser, which has no Node or Bun globals." }));

export default [
  {
    files: ["src/**/*.ts", "src/**/*.tsx"],
    languageOptions: {
      parser: tsParser,
      parserOptions: { ecmaVersion: "latest", sourceType: "module" },
      globals: globals.browser,
    },
    plugins: { "@typescript-eslint": tsPlugin, "react-hooks": reactHooks },
    rules: {
      "@typescript-eslint/no-unused-vars": ["error", { argsIgnorePattern: "^_", varsIgnorePattern: "^_", ignoreRestSiblings: true }],
      "@typescript-eslint/no-explicit-any": "error",
      "react-hooks/rules-of-hooks": "error",
      "react-hooks/exhaustive-deps": "warn",
      "no-unused-vars": "off",
      "no-undef": "off",
      "no-restricted-globals": ["error", ...nonBrowserGlobals],
      "no-async-promise-executor": "error",
      "no-case-declarations": "error",
      "no-prototype-builtins": "error",
      "prefer-const": "error",
      eqeqeq: ["error", "smart"],
    },
  },
  {
    // Run under Bun: the web app's tests, the API suite and the server's fixture generators.
    files: ["src/**/*.test.ts", "src/api-tests/**/*.ts", "src/server/**/*.ts"],
    languageOptions: { globals: globals.node },
    rules: { "no-restricted-globals": "off" },
  },
  {
    files: ["src/**/*.test.ts", "src/api-tests/**/*.ts"],
    rules: { "@typescript-eslint/no-explicit-any": "off" },
  },
  { ignores: ["build/**", "node_modules/**", "coverage/**", "data/**", "target/**"] },
];
