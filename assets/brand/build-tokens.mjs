import { readFileSync } from "node:fs";

const tokens = JSON.parse(readFileSync(new URL("./tokens.json", import.meta.url), "utf8"));
const { color, ...shared } = tokens;

function declarations(group, prefix, indent) {
  return Object.entries(group).flatMap(([name, value]) => {
    const property = `${prefix}-${name}`;
    return typeof value === "object"
      ? declarations(value, property, indent)
      : `${indent}${property}: ${value};`;
  });
}

function rule(selector, values, indent = "") {
  return [`${indent}${selector} {`, ...values, `${indent}}`].join("\n");
}

function theme(selector, name, indent = "") {
  const propertyIndent = `${indent}  `;
  return rule(selector, [
    `${propertyIndent}color-scheme: ${name};`,
    ...declarations(color[name], "--gib-color", propertyIndent),
  ], indent);
}

const stylesheet = [
  "/* Generated from tokens.json by build-tokens.mjs. */",
  rule(":root", declarations(shared, "--gib", "  ")),
  theme(':root, [data-gib-theme="light"]', "light"),
  theme('[data-gib-theme="dark"]', "dark"),
  [
    "@media (prefers-color-scheme: dark) {",
    theme(":root:not([data-gib-theme])", "dark", "  "),
    "}",
  ].join("\n"),
  [
    "@media (prefers-reduced-motion: reduce) {",
    rule(":root", [
      "    --gib-motion-fast: 0ms;",
      "    --gib-motion-standard: 0ms;",
    ], "  "),
    "}",
  ].join("\n"),
];

process.stdout.write(stylesheet.join("\n\n") + "\n");
