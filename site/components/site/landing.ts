// Shared by the product and enterprise landing pages.
export const landing = {
  page: "k-home mx-auto w-full max-w-(--fd-layout-width) px-4 sm:px-8 lg:px-12",
  hero: "k-hero relative grid gap-8 pt-10 pb-14 lg:grid-cols-[minmax(0,1fr)_minmax(0,1.1fr)] lg:items-center lg:gap-12 lg:pt-20 lg:pb-24",
  badge: "inline-flex min-h-8 items-center gap-2 rounded-full border bg-fd-background px-3 font-mono text-[13px] text-fd-muted-foreground transition-colors hover:border-fd-primary hover:text-fd-foreground",
  dot: "size-1.5 rounded-full bg-fd-primary shadow-[0_0_0_3px_color-mix(in_oklab,var(--color-fd-primary)_20%,transparent)]",
  title: "k-title mt-5 text-[clamp(2.4rem,1.5rem+4vw,4.25rem)] leading-[1.04] font-bold tracking-[-0.04em] text-balance",
  lead: "mt-5 max-w-xl text-lg leading-relaxed text-pretty text-fd-muted-foreground",
  actions: "mt-6 flex flex-wrap gap-3",
  primary: "k-button inline-flex min-h-11 items-center rounded-xl bg-fd-primary px-5 text-[15px] font-semibold text-fd-primary-foreground",
  secondary: "k-button inline-flex min-h-11 items-center rounded-xl border bg-fd-background px-5 text-[15px] font-semibold",
} as const;
