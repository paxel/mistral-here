// JSON read from a string is `unknown`, not `any` as the standard library has it: the reader
// says which shape it expects with a JSDoc cast, and nothing untyped flows on. A declaration
// merged in later wins over the library's own overload.
interface JSON {
  parse(text: string, reviver?: (this: unknown, key: string, value: unknown) => unknown): unknown;
}
