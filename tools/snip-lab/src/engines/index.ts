import { audioReplaceEngine } from "./audioReplace";
import { skipEngine } from "./skip";
import type { SnipEngine } from "./types";

/** Every snip type the lab can test. Add new experiments here. */
export const ENGINES: SnipEngine[] = [audioReplaceEngine, skipEngine];
export const engineFor = (type: string) => ENGINES.find((e) => e.type === type);
