import { serializeJsonLd } from "@/lib/structured-data";

export function JsonLd({ data }: { data: object }) {
  return (
    <script
      type="application/ld+json"
      // biome-ignore lint/security/noDangerouslySetInnerHtml: serializeJsonLd escapes `<` and script-breaking characters
      dangerouslySetInnerHTML={{ __html: serializeJsonLd(data) }}
    />
  );
}
