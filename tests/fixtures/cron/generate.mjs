// Writes golden.json: what the TypeScript omqueue answers for the tables below.
// The tests in src/cron.rs hold the Rust module to it.
//
//   node tests/fixtures/cron/generate.mjs PATH_TO_A_BUILT_OMQUEUE_CHECKOUT
//
// Zone windows stay in the past: future rules change with the time zone
// database, and the tests read the one of the system.

import { writeFileSync } from "node:fs";
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";

const checkout = process.argv[2];
if (checkout === undefined) {
  console.error("usage: node generate.mjs PATH_TO_A_BUILT_OMQUEUE_CHECKOUT");
  process.exit(2);
}
const { canonicalizeCron, enumerateRecurringScheduleCandidates } = await import(
  pathToFileURL(resolve(checkout, "dist/src/schedule.js")).href
);

const HOUR = 3_600_000;

// [after, until, expressions], in UTC: the fields themselves.
const CALENDAR = [
  // Lists, ranges, steps, leading zeros, odd spacing.
  ["2026-01-01T11:57Z", "2026-01-01T12:03Z", ["* * * * *", "* 12 * * *"]],
  [
    "2025-12-31T23:59Z",
    "2026-01-02T00:00Z",
    [
      "0 */5 * * *",
      "00 0,6-8,20-23/3 * * *",
      "5-20/7,59 4 * * *",
      "*/25 05 * * *",
      "0-59/59 3-3 * * *",
      "  7\t1,1,1-2   * * * ",
    ],
  ],
  // Months, month ends and leap days (2100 has none).
  ["2025-01-01T00:00Z", "2026-01-01T00:00Z", ["0 0 31 * *", "0 0 30,31 1-4 *"]],
  ["2025-01-01T00:00Z", "2026-01-01T00:00Z", ["0 0 1 */3 *", "0 0 1 2-11/4,12 *"]],
  ["2025-01-01T00:00Z", "2026-12-31T23:59Z", ["59 23 31 12 *", "0 0 30 2 *"]],
  ["1995-01-01T00:00Z", "2005-01-01T00:00Z", ["0 12 29 2 *"]],
  ["2095-01-01T00:00Z", "2105-01-01T00:00Z", ["0 12 29 2 *", "0 12 28-31 2 *"]],
  // Day fields. Both have to match when either starts with '*' ...
  [
    "2026-02-01T00:00Z",
    "2026-03-15T00:00Z",
    [
      "0 9 * * 5",
      "0 9 13 * *",
      "0 9 */2 * 1-5",
      "0 9 */10,13 * 5",
      "0 9 *,13 * 5",
      "0 9 13 * */5",
      "0 9 1-20 * */2,5",
      "0 9 * * 0",
      "0 9 * * 7",
      "0 9 * * 5-7",
      "0 9 * * */7",
      "0 9 * * 1-7/3",
      // ... else one is enough, also when a field merely selects every value.
      "0 9 13 * 5",
      "0 9 8-14 * 1",
      "0 9 1,15 * 07",
    ],
  ],
  [
    "2026-02-01T00:00Z",
    "2026-02-11T00:00Z",
    ["0 9 1-31 * 1", "0 9 1,* * 1", "0 9 1 * 0-6", "0 9 1 * 1-7", "0 9 1 * 5,*"],
  ],
];

// Offset changes: [zone, the UTC minute of the change, more expressions].
const CHANGES = [
  // Midnight doesn't exist, then 23:00 happens twice.
  ["America/Sao_Paulo", "2017-10-15T03:00Z", ["0 0 15 10 *", "0 0 * * 0"]],
  ["America/Sao_Paulo", "2018-02-18T02:00Z", ["30 23 17 2 *", "30 23 * * 6"]],
  ["America/New_York", "2026-03-08T07:00Z", ["30 2 8 3 *", "30 23 7 3 *"]],
  ["America/New_York", "2025-11-02T06:00Z", ["30 1 2 11 *"]],
  ["Europe/London", "2026-03-29T01:00Z", ["30 1 * * 0"]],
  ["Europe/London", "2025-10-26T01:00Z", ["30 1 * * 0"]],
  // Half an hour.
  ["Australia/Lord_Howe", "2025-10-04T15:30Z", ["*/5 2 * * *", "45 1 * * 0"]],
  ["Australia/Lord_Howe", "2026-04-04T15:00Z", ["*/5 1 * * *"]],
  // 15 minutes, for good.
  ["Asia/Kathmandu", "1985-12-31T18:30Z", ["*/5 0 * * *"]],
  // Back an hour for Ramadan.
  ["Africa/Casablanca", "2026-02-15T02:00Z", ["30 2 * * *"]],
  ["Africa/Casablanca", "2026-03-22T02:00Z", ["30 2 * * *"]],
  // Friday 2011-12-30 doesn't exist.
  ["Pacific/Apia", "2011-12-30T10:00Z", ["0 12 * * 5", "0 12 30 12 *", "0 12 30,31 * *"]],
  // 00:01 back to 23:01 the day before.
  ["America/St_Johns", "2010-11-07T02:31Z", ["*/10 23 * * 6"]],
  // Two hours.
  ["Antarctica/Troll", "2025-10-26T01:00Z", ["30 1,2 * * *"]],
  // 44 minutes and 30 seconds.
  ["Africa/Monrovia", "1972-01-07T00:44Z", ["*/5 0 7 1 *", "59 23 * * *"]],
];

// [zone, after, until, expressions]: longer windows.
const SPANS = [
  // Ends at the change itself, whose day doesn't match.
  ["America/Sao_Paulo", "2017-10-14T00:00Z", "2017-10-15T03:00Z", ["30 23 14 10 *"]],
  ["Asia/Kathmandu", "2026-01-31T00:00Z", "2026-03-02T00:00Z", ["15 0 28-31 * *"]],
  // 8 March is the day of the change in 2015, 2020 and 2026.
  ["America/New_York", "2014-01-01T00:00Z", "2026-12-01T00:00Z", ["30 2 8 3 *"]],
  ["America/Sao_Paulo", "2015-01-01T00:00Z", "2026-01-01T00:00Z", ["0 0 29 2 *"]],
  ["Europe/London", "2025-01-01T00:00Z", "2026-01-01T00:00Z", ["0 1 26-31 3,10 *"]],
];

const INVALID = [
  "* * * *",
  "* * * * * *",
  "@daily",
  "60 * * * *",
  "60 24 * * 8",
  "* 24 * * *",
  "* * 0 * *",
  "* * 32 * *",
  "* * * 0 *",
  "* * * 13 *",
  "* * * * 8",
  "99999999999999999999 * * * *",
  "* * * JAN *",
  "* * * * MON",
  "-1 * * * *",
  "+1 * * * *",
  "1.5 * * * *",
  "? * * * *",
  "** * * * *",
  "1, * * * *",
  ",1 * * * *",
  "* 1,,2 * * *",
  "5-1 * * * *",
  "* * * * 5-0",
  "1-2-3 * * * *",
  "1- * * * *",
  "- * * * *",
  "*-5 * * * *",
  "1-60 * * * *",
  "5/15 * * * *",
  "/5 * * * *",
  "*/ * * * *",
  "*/0 * * * *",
  "*/60 * * * *",
  "* * * * */8",
  "*/x * * * *",
  "*/5/2 * * * *",
  "0-30/-5 * * * *",
];

const minute = (instant) => new Date(instant).toISOString().replace(":00.000Z", "Z");

function windowOf(zone, after, until, cron) {
  const [from, to] = [after, until].map((instant) => new Date(instant).getTime());
  const due = enumerateRecurringScheduleCandidates(canonicalizeCron(cron), zone, from, to);
  return {
    zone,
    cron,
    after: minute(from),
    until: minute(to),
    due: Object.fromEntries(
      due.map(({ scheduledAt, localMinute }) => [minute(scheduledAt), localMinute]),
    ),
  };
}

function reasonAgainst(cron) {
  try {
    canonicalizeCron(cron);
  } catch (error) {
    return error.diagnostic.evidence.reason;
  }
  throw new Error(`omqueue accepts '${cron}'`);
}

const due = [
  ...CALENDAR.flatMap(([after, until, crons]) =>
    crons.map((cron) => windowOf("UTC", after, until, cron)),
  ),
  ...CHANGES.flatMap(([zone, change, crons]) => {
    const at = Date.parse(change);
    return [
      windowOf(zone, at - 3 * HOUR, at + 3 * HOUR, "*/15 * * * *"),
      windowOf(zone, at - 48 * HOUR, at + 48 * HOUR, "0 0-3,23 * * *"),
      ...crons.map((cron) => windowOf(zone, at - 240 * HOUR, at + 240 * HOUR, cron)),
    ];
  }),
  ...SPANS.flatMap(([zone, after, until, crons]) =>
    crons.map((cron) => windowOf(zone, after, until, cron)),
  ),
];
const invalid = Object.fromEntries(INVALID.map((cron) => [cron, reasonAgainst(cron)]));

const lines = (values) => values.map((value) => `    ${value}`).join(",\n");
writeFileSync(
  new URL("golden.json", import.meta.url),
  `{
  "due": [
${lines(due.map((window) => JSON.stringify(window)))}
  ],
  "invalid": {
${lines(Object.entries(invalid).map((pair) => pair.map((text) => JSON.stringify(text)).join(": ")))}
  }
}
`,
);
