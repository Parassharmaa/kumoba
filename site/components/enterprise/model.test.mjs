import assert from "node:assert/strict";
import test from "node:test";
import { contact, draft, estimate, hosts } from "./model.mjs";

test("a fixed host includes two disks, additional throughput and metrics", () => {
  const bill = estimate(hosts[0], 1, 3, 730, 17);
  assert.equal(bill.min, 1);
  assert.equal(bill.max, 1);
  assert.equal(bill.storage.toFixed(2), "23.28");
  assert.equal(bill.total.toFixed(2), "285.39");
});

test("charge only for extra hosts during peak hours", () => {
  const bill = estimate(hosts[1], 7, 8, 146, 17);
  assert.equal(bill.min, 1);
  assert.equal(bill.max, 2);
  assert.equal(bill.metrics.toFixed(3), "0.528");
  assert.equal(bill.total.toFixed(2), "644.18");
  assert.equal(estimate(hosts[1], 7, 14, 730, 17).total.toFixed(2), "1062.31");
  assert.equal(estimate(hosts[1], 14, 21, 730, 29).total.toFixed(2), "1596.96");
  assert.equal(estimate(hosts[2], 7, 14, 730, 17).total.toFixed(2), "1680.41");
});

test("draft keeps newlines, plus addresses and query-like text in the body", () => {
  const uri = new URL(
    draft("Kumoba Enterprise — LTS", "QA+bot@example.org\n日本語 #1 &bcc=other@example.org"),
  );
  assert.equal(uri.protocol, "mailto:");
  assert.equal(uri.pathname, contact);
  assert.deepEqual([...uri.searchParams.keys()], ["subject", "body"]);
  assert.equal(uri.searchParams.get("body"), "QA+bot@example.org\r\n日本語 #1 &bcc=other@example.org");
});

test("custom unit prices cover the selected machine, volumes, throughput and monitoring", () => {
  const machine = { ...hosts[0], rate: 1 };
  const bill = estimate(machine, 1, 3, 1, 22, { gp3: 0.1, throughput: 0.04, metrics: 1 });
  assert.equal(bill.compute, 730);
  assert.equal(bill.storage, 23);
  assert.equal(bill.total, 776);
});
