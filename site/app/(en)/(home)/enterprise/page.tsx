import { EnterprisePage, enterpriseMetadata } from "@/components/enterprise/page";

export const metadata = enterpriseMetadata("en");

export default function Page() {
  return <EnterprisePage lang="en" />;
}
