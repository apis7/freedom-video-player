// Writes the nginx snippet for /download/latest from src/config.ts, so the
// release URL lives in exactly one place. Run by the Dockerfile:
//   node scripts/gen-nginx-redirects.mjs > nginx-redirects.conf
import { RELEASES_URL } from "../src/config.ts";

if (!/^https:\/\/[^\s";'{}]+$/.test(RELEASES_URL)) {
  console.error(`Refusing to write redirect: unexpected RELEASES_URL "${RELEASES_URL}"`);
  process.exit(1);
}
process.stdout.write(`location = /download/latest {\n  return 302 ${RELEASES_URL};\n}\n`);
