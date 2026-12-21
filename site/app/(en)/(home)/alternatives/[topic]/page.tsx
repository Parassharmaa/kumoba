import { FieldPage, fieldMetadata } from "@/components/field/page";
import { alternatives, type Alternative } from "@/lib/field-pages";

export const dynamicParams = false;
export function generateStaticParams() {
  return alternatives.map((topic) => ({ topic }));
}

type Props = { params: Promise<{ topic: Alternative }> };

export async function generateMetadata({ params }: Props) {
  return fieldMetadata((await params).topic, "en");
}

export default async function Page({ params }: Props) {
  return <FieldPage id={(await params).topic} lang="en" />;
}
