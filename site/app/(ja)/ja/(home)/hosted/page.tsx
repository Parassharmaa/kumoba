import { HostedPage, hostedMetadata } from "@/components/hosted/page";

export const metadata = hostedMetadata("ja");

export default function Page() {
  return <HostedPage lang="ja" />;
}
