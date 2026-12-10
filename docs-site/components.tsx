import { Card, Cards } from 'fumadocs-ui/components/card';
import { Blocks, BookOpen, History, Rocket, Settings, Workflow } from 'lucide-react';

const entries = [
  { href: '/guides/quick-start/', title: 'Quick start', icon: <Rocket />,
    description: 'Add the crates and run a first example.' },
  { href: '/how-it-works/', title: 'How it works', icon: <Workflow />,
    description: 'The chain from market data to the books.' },
  { href: '/concepts/', title: 'Concepts', icon: <BookOpen />,
    description: 'The design of the node, part by part.' },
  { href: '/reference/', title: 'Reference', icon: <Blocks />,
    description: 'Each crate: its API, rules and examples.' },
  { href: '/guides/configuration/', title: 'Configuration', icon: <Settings />,
    description: 'Every setting, its bounds and an example.' },
  { href: '/changelog/', title: 'Changelog', icon: <History />,
    description: 'What changed, release by release.' },
];

export function LandingCards() {
  return (
    <Cards className="mb-8">
      {entries.map((entry) => (
        <Card key={entry.href} {...entry} />
      ))}
    </Cards>
  );
}
