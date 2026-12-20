import { useLayoutEffect, type RefObject, type TextareaHTMLAttributes } from 'react';

interface ComposerTextareaProps extends TextareaHTMLAttributes<HTMLTextAreaElement> {
  ref: RefObject<HTMLTextAreaElement | null>;
  value: string;
}

export function ComposerTextarea({
  ref, value, onKeyDown, className = '', ...props
}: ComposerTextareaProps) {
  useLayoutEffect(() => {
    const field = ref.current;
    if (!field || 'fieldSizing' in field.style) return;
    field.style.height = 'auto';
    field.style.height = `${field.scrollHeight}px`;
  }, [ref, value]);

  return (
    <textarea
      {...props}
      ref={ref}
      rows={1}
      value={value}
      className={`w-full field-sizing-content max-h-[200px] resize-none bg-transparent text-sm focus:outline-none ${className}`}
      onKeyDown={(event) => {
        // Enter and the navigation keys belong to the IME until it commits.
        if (!event.nativeEvent.isComposing) onKeyDown?.(event);
      }}
    />
  );
}
