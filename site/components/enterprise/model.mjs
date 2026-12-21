// Tokyo Linux On-Demand USD, 2026-12-19. Each host gets a 30 GiB root volume
// and one gp3 data volume provisioned for 250 MiB/s (125 MiB/s included).
export const hours = 730;
export const metricsPerHost = 0.44;
export const gp3 = 0.096;
export const throughput = (250 - 125) * 0.048;
export const hosts = [
  { type: "r8i.xlarge", rate: 0.33516, slots: 3, data: 150, cpu: 4, ram: 32 },
  { type: "r8i.2xlarge", rate: 0.67032, slots: 7, data: 250, cpu: 8, ram: 64 },
  { type: "m8i.4xlarge", rate: 1.09368, slots: 7, data: 250, cpu: 16, ram: 64 },
];

export function estimate(host, base, peak, burstHours, overhead) {
  const min = Math.ceil(base / host.slots);
  const max = Math.ceil(peak / host.slots);
  const billed = hours * min + (max - min) * burstHours;
  const compute = billed * host.rate;
  const storage = (billed / hours) * ((30 + host.data) * gp3 + throughput);
  const metrics = (billed / hours) * metricsPerHost;
  return { min, max, compute, storage, metrics, total: compute + storage + metrics + overhead };
}

export const contact = "mail2paras.s@gmail.com";

export function draft(subject, body) {
  return (
    "mailto:" +
    contact +
    "?subject=" +
    encodeURIComponent(subject.replace(/[\r\n]/g, " ")) +
    "&body=" +
    encodeURIComponent(body.replace(/\r?\n/g, "\r\n"))
  );
}
