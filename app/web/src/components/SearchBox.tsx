import type { InputHTMLAttributes } from 'react';
import { RiSearchLine } from 'react-icons/ri';

export function SearchBox({ className = '', ...rest }: InputHTMLAttributes<HTMLInputElement>) {
  return (
    <div
      className={`min-w-48 flex-1 flex items-center gap-2 px-3 border border-line rounded-xl bg-surface focus-within:border-accent ${className}`}
    >
      <RiSearchLine className="text-ink-soft" />
      <input
        type="text"
        className="min-w-0 w-full border-none outline-none py-1.5 bg-transparent text-sm"
        {...rest}
      />
    </div>
  );
}
