// The sample data, generated on the device: nothing to download. The same seed
// gives the same rows every time, in both formats.

const COUNTRIES = ["US", "DE", "TR", "GB", "FR", "JP", "BR", "IN", "CA", "AU", "NL", "ES"];
const CATEGORIES = ["books", "games", "tools", "toys", "grocery", "music", "garden", "sports"];
const TAGS = ["gift", "express", "returned", "new_customer"];

export const SAMPLE_ROWS = 1_000_000;

/** For --validate. About one order in 100,000 has no amount. */
export const SCHEMA = `{
  "order_id": {"type": "integer", "required": true},
  "amount": {"type": "float", "required": true, "min": 0},
  "quantity": {"type": "integer", "min": 1, "max": 12}
}
`;

/** Orders as CSV or NDJSON, in pieces for a Blob. */
export function generate(json, rows = SAMPLE_ROWS) {
  let seed = 0x9e3779b9; // mulberry32
  const rand = () => {
    seed = (seed + 0x6d2b79f5) | 0;
    let t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
  const below = (n) => (rand() * n) | 0;
  const two = (n) => (n < 10 ? "0" : "") + n;
  const enc = new TextEncoder(), pieces = [];
  let text = json ? "" : "order_id,customer_id,country,category,amount,quantity,order_date\n";
  for (let id = 1; id <= rows; id++) {
    const customer = 1 + ((rand() * rand() * 60000) | 0); // a few customers order a lot
    const country = COUNTRIES[(rand() * rand() * COUNTRIES.length) | 0];
    const category = CATEGORIES[below(CATEGORIES.length)];
    const cents = 100 + ((rand() * rand() * 99900) | 0);
    const amount = id % 99991 === 0 ? "" : `${(cents / 100) | 0}.${two(cents % 100)}`;
    const quantity = 1 + below(12);
    const date = `${2023 + below(3)}-${two(1 + below(12))}-${two(1 + below(28))}`;
    const tag = TAGS[below(TAGS.length * 2)];
    text += json
      ? `{"order_id":${id},"customer":{"id":${customer},"country":"${country}"},"category":"${category}","amount":${amount || "null"},"quantity":${quantity},"order_date":"${date}","tags":[${tag ? `"${tag}"` : ""}]}\n`
      : `${id},${customer},${country},${category},${amount},${quantity},${date}\n`;
    if (text.length > 1 << 20) { pieces.push(enc.encode(text)); text = ""; }
  }
  pieces.push(enc.encode(text));
  return pieces;
}
