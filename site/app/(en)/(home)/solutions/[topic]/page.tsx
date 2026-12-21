import { FieldPage, fieldMetadata } from "@/components/field/page";
import { solutions, type Solution } from "@/lib/field-pages";

export const dynamicParams = false;
export function generateStaticParams() {
  return solutions.map((topic) => ({ topic }));
}

type Props = { params: Promise<{ topic: Solution }> };

export async function generateMetadata({ params }: Props) {
  return fieldMetadata((await params).topic, "en");
}

export default async function Page({ params }: Props) {
  return <FieldPage id={(await params).topic} lang="en" />;
}
