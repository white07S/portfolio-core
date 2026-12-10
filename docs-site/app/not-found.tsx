import { DocsBody, DocsPage, DocsTitle } from 'fumadocs-ui/layouts/notebook/page';

export default function NotFound() {
  return (
    <DocsPage>
      <DocsTitle>Page not found</DocsTitle>
      <DocsBody>There is no page at this address. Use the search or the tabs above.</DocsBody>
    </DocsPage>
  );
}
