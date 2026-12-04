// `temzdf/path/windows`: JSR's `@std/path/windows` (Windows paths on any OS),
// but `resolve`: scripts have no process working directory
// (`temzdf/pwd`'s `resolve` takes the one in effect; `relative` and others
// reaching one throw a TypeError).
export {
  basename,
  common,
  DELIMITER,
  dirname,
  extname,
  format,
  fromFileUrl,
  globToRegExp,
  isAbsolute,
  isGlob,
  join,
  joinGlobs,
  normalize,
  normalizeGlob,
  parse,
  relative,
  SEPARATOR,
  SEPARATOR_PATTERN,
  toFileUrl,
  toNamespacedPath,
} from "@std/path/windows";
export type { GlobOptions, ParsedPath } from "@std/path/windows";
