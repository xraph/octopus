'use client';

import Link from 'fumadocs-core/link';
import { usePathname } from 'next/navigation';
import { useEffect, useState } from 'react';
import { cn } from '@/lib/cn';
import { buttonVariants } from 'fumadocs-ui/components/ui/button';

interface SearchResult {
  id: string;
  type: 'page' | 'heading' | 'text';
  url: string;
  content: string;
}

const maxSuggestions = 4;

async function getSuggestions(
  pathname: string,
  signal: AbortSignal,
): Promise<SearchResult[]> {
  // `/docs/rate-limiting/redis` is searched as `rate limiting redis`
  const query = pathname
    .replace(/^\/docs\/?/, '')
    .replace(/[^\p{L}\p{N}]+/gu, ' ')
    .trim();
  if (!query) return [];

  const res = await fetch(`/api/search?${new URLSearchParams({ query })}`, {
    signal,
  });
  if (!res.ok) throw new Error(`search answered ${res.status}`);

  const results: SearchResult[] = await res.json();
  return results
    .filter((result) => result.type === 'page')
    .slice(0, maxSuggestions);
}

export function NotFound() {
  return (
    <div className="flex flex-col items-center justify-center text-center gap-4 flex-1 p-8 me-(--fd-toc-width)">
      <h1 className="text-4xl font-bold font-mono">Not Found</h1>
      <div className="w-full border border-fd-foreground/50 border-dashed p-4 max-w-[400px]">
        <Alternative />
      </div>
    </div>
  );
}

function Alternative() {
  const pathname = usePathname();
  const [suggestions, setSuggestions] = useState<SearchResult[]>();

  useEffect(() => {
    const controller = new AbortController();
    setSuggestions(undefined);

    getSuggestions(pathname, controller.signal)
      .then(setSuggestions)
      .catch(() => {
        // Suggestions are a bonus: without them the page still says "Not Found".
        if (!controller.signal.aborted) setSuggestions([]);
      });

    return () => controller.abort();
  }, [pathname]);

  if (!suggestions) {
    return (
      <p className="text-sm text-fd-muted-foreground">
        Finding Alternatives...
      </p>
    );
  }

  if (suggestions.length === 0) {
    return (
      <div>
        <p className="mb-2">No Alternative Found</p>
        <Link href="/" className={cn(buttonVariants({ variant: 'secondary' }))}>
          Return to Home
        </Link>
      </div>
    );
  }

  return (
    <div>
      <h2 className="mb-4">Maybe you are looking for</h2>

      <div className="flex flex-col gap-2">
        {suggestions.map((page) => (
          <Link
            key={page.id}
            href={page.url}
            className="block text-sm p-3 rounded-lg border bg-fd-card text-fd-card-foreground shadow-md transition-colors hover:bg-fd-accent hover:text-fd-accent-foreground"
          >
            <p className="font-medium">{page.content}</p>
            <p className="text-fd-muted-foreground">{page.url}</p>
          </Link>
        ))}
      </div>
    </div>
  );
}
