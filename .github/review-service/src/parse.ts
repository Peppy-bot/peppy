// Parsers that turn an unknown value into a typed value, or refuse it with a
// message that names the place of the fault. The request bodies of the CI
// endpoints, the forms of the pages and the answers of GitHub go through
// these parsers once, where they come in.

import { characterCount } from "./codec";

export class ParseError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "ParseError";
  }
}

export type Parser<T> = (value: unknown, place: string) => T;
export type Parsed<P> = P extends Parser<infer T> ? T : never;

type Shape = Record<string, Parser<unknown>>;
type ParsedShape<S extends Shape> = { [K in keyof S]: Parsed<S[K]> };

function refuse(place: string, problem: string): never {
  throw new ParseError(`${place} ${problem}`);
}

function isPlainObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function parseFields<S extends Shape>(
  shape: S,
  value: Record<string, unknown>,
  place: string,
): ParsedShape<S> {
  const result: Record<string, unknown> = {};
  for (const [field, parser] of Object.entries(shape)) {
    if (!Object.hasOwn(value, field)) {
      refuse(place, `has no field "${field}"`);
    }
    result[field] = parser(value[field], `${place}.${field}`);
  }
  return result as ParsedShape<S>;
}

// An object with exactly the fields of the shape. An unknown field is a fault.
export function strictObject<S extends Shape>(shape: S): Parser<ParsedShape<S>> {
  return (value, place) => {
    if (!isPlainObject(value)) {
      refuse(place, "must be an object");
    }
    const unknownField = Object.keys(value).find((field) => !Object.hasOwn(shape, field));
    if (unknownField !== undefined) {
      refuse(place, `has the unknown field "${unknownField}"`);
    }
    return parseFields(shape, value, place);
  };
}

// An object with the fields of the shape at least. The answers of GitHub
// have many fields that the service does not read.
export function looseObject<S extends Shape>(shape: S): Parser<ParsedShape<S>> {
  return (value, place) => {
    if (!isPlainObject(value)) {
      refuse(place, "must be an object");
    }
    return parseFields(shape, value, place);
  };
}

export function text(limits: { min: number; max: number }): Parser<string> {
  return (value, place) => {
    if (typeof value !== "string") {
      refuse(place, "must be a string");
    }
    const count = characterCount(value);
    if (count < limits.min || count > limits.max) {
      refuse(place, `must have ${limits.min} to ${limits.max} characters`);
    }
    return value;
  };
}

export const anyText: Parser<string> = (value, place) => {
  if (typeof value !== "string") {
    refuse(place, "must be a string");
  }
  return value;
};

export function pattern(expression: RegExp, description: string): Parser<string> {
  return (value, place) => {
    if (typeof value !== "string" || !expression.test(value)) {
      refuse(place, `must be ${description}`);
    }
    return value;
  };
}

export function integer(limits: { min: number; max?: number }): Parser<number> {
  const max = limits.max ?? Number.MAX_SAFE_INTEGER;
  return (value, place) => {
    if (typeof value !== "number" || !Number.isSafeInteger(value)) {
      refuse(place, "must be an integer");
    }
    if (value < limits.min || value > max) {
      refuse(place, `must be an integer from ${limits.min} to ${max}`);
    }
    return value;
  };
}

export const boolean: Parser<boolean> = (value, place) => {
  if (typeof value !== "boolean") {
    refuse(place, "must be true or false");
  }
  return value;
};

export function oneOf<const T extends string>(values: readonly T[]): Parser<T> {
  return (value, place) => {
    const found = values.find((candidate) => candidate === value);
    if (found === undefined) {
      refuse(place, `must be one of: ${values.join(", ")}`);
    }
    return found;
  };
}

export function nullable<T>(parser: Parser<T>): Parser<T | null> {
  return (value, place) => (value === null ? null : parser(value, place));
}

export function list<T>(parser: Parser<T>, limits: { min: number; max: number }): Parser<T[]> {
  return (value, place) => {
    if (!Array.isArray(value)) {
      refuse(place, "must be a list");
    }
    if (value.length < limits.min || value.length > limits.max) {
      refuse(place, `must have ${limits.min} to ${limits.max} entries`);
    }
    return value.map((entry, index) => parser(entry, `${place}[${index}]`));
  };
}

// Applies a check that needs more than one field, after the fields are parsed.
export function refined<T, U>(parser: Parser<T>, refine: (value: T, place: string) => U): Parser<U> {
  return (value, place) => refine(parser(value, place), place);
}
