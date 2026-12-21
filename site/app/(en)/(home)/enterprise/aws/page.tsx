import { AwsPage, enterpriseMetadata } from "@/components/enterprise/page";

export const metadata = enterpriseMetadata("en", true);

export default function Page() {
  return <AwsPage lang="en" />;
}
