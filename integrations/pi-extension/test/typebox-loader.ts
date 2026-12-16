/**
 * Minimal Node module hook for standalone test execution without `node_modules`.
 * If `typebox` is installed in the environment, delegates to it; otherwise
 * provides a JSON-Schema-compatible `Type` builder matching TypeBox v1.
 */
import { registerHooks } from "node:module";

const SHIM_SOURCE = `
const OPTIONAL = Symbol.for("pi-namedrop.typebox.optional");

function withMeta(schema, options) {
  if (!options || typeof options !== "object") return schema;
  return { ...options, ...schema };
}

export const Type = {
  Object(properties = {}, options) {
    const cleanProps = {};
    const required = [];
    for (const [key, prop] of Object.entries(properties)) {
      if (prop && prop[OPTIONAL]) {
        const { [OPTIONAL]: _ignored, ...rest } = prop;
        cleanProps[key] = rest;
      } else {
        cleanProps[key] = prop;
        required.push(key);
      }
    }
    const schema = {
      type: "object",
      ...(required.length > 0 ? { required } : {}),
      properties: cleanProps,
    };
    return withMeta(schema, options);
  },
  String(options) {
    return withMeta({ type: "string" }, options);
  },
  Number(options) {
    return withMeta({ type: "number" }, options);
  },
  Integer(options) {
    return withMeta({ type: "integer" }, options);
  },
  Boolean(options) {
    return withMeta({ type: "boolean" }, options);
  },
  Array(items, options) {
    return withMeta({ type: "array", items }, options);
  },
  Optional(schema) {
    return { ...schema, [OPTIONAL]: true };
  },
  Union(anyOf, options) {
    return withMeta({ anyOf }, options);
  },
  Literal(value, options) {
    return withMeta({ type: typeof value, const: value }, options);
  },
  Unsafe(schema) {
    return { ...schema };
  },
  Record(keySchema, valueSchema, options) {
    return withMeta({ type: "object", additionalProperties: valueSchema }, options);
  },
  Unknown(options) {
    return withMeta({}, options);
  },
};
`;

const SHIM_URL = `data:text/javascript;base64,${Buffer.from(SHIM_SOURCE, "utf8").toString("base64")}`;

// The standalone tests compare text, not Pi's terminal wrapping.
const TEXT_URL = "data:text/javascript," + encodeURIComponent(`
  export class Text {
    constructor(text) { this.text = text; }
    render() { return this.text.split("\\n"); }
  }
`);

registerHooks({
  resolve(specifier, context, nextResolve) {
    const tui = specifier === "@earendil-works/pi-tui";
    if (tui || specifier === "typebox" || specifier === "@sinclair/typebox") {
      try {
        return nextResolve(specifier, context);
      } catch {
        return {
          url: tui ? TEXT_URL : SHIM_URL,
          shortCircuit: true,
        };
      }
    }
    return nextResolve(specifier, context);
  },
});
