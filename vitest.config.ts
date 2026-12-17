import { defineConfig } from "vitest/config";

const DOM_TEST_GLOBS = [
  "src/hooks/__tests__/**/*.test.{ts,tsx}",
  "src/components/**/*.test.{ts,tsx}",
];

export default defineConfig({
  test: {
    // Vitest 4 replaced `environmentMatchGlobs` with `test.projects`.
    // Vitest must not discover Playwright's e2e/*.test.ts files — importing
    // them outside the Playwright runner throws "test() called here" and
    // fails the whole suite. They run via `npm run test:e2e` instead.
    projects: [
      {
        test: {
          name: "dom",
          environment: "jsdom",
          include: DOM_TEST_GLOBS,
        },
      },
      {
        test: {
          name: "node",
          environment: "node",
          include: ["src/**/*.test.{ts,tsx}"],
          exclude: DOM_TEST_GLOBS,
        },
      },
    ],
  },
});
