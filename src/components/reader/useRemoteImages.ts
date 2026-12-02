import {
  useRef,
  useState,
  type Dispatch,
  type RefObject,
  type SetStateAction,
} from "react";
import { api } from "../../api";
import { strings } from "../../i18n";
import type { SanitizedMail } from "../../security";
import type { Attachment, MessageDetail } from "../../types";
import { hydrateInlineImages } from "./readerUtils";
import { errorText } from "../../errors";

const MAX_MESSAGE_REMOTE_IMAGE_BYTES = 10 * 1024 * 1024;
const MAX_MESSAGE_REMOTE_IMAGE_PIXELS = 20_000_000;
let remoteImageRequestTail: Promise<void> = Promise.resolve();

async function withRemoteImageSlot<T>(
  work: () => Promise<T>,
  isCurrent: () => boolean,
): Promise<T | undefined> {
  const previous = remoteImageRequestTail;
  let release = () => {};
  remoteImageRequestTail = new Promise<void>((resolve) => {
    release = resolve;
  });
  await previous;
  try {
    if (!isCurrent()) return undefined;
    return await work();
  } finally {
    release();
  }
}

interface Options {
  message?: MessageDetail;
  sanitized?: SanitizedMail;
  currentLoadedHtml?: string;
  inlineAttachments: Attachment[];
  contentOperationRef: RefObject<number>;
  setLoadedHtml: Dispatch<
    SetStateAction<
      | {
          messageId: number;
          html: string;
          sourceHtml?: string;
          remoteAttempted?: boolean;
        }
      | undefined
    >
  >;
  setError: (error?: string) => void;
}

function isImageDataUrl(value: unknown): value is string {
  return typeof value === "string" && value.startsWith("data:image/");
}

export function useRemoteImages({
  message,
  sanitized,
  currentLoadedHtml,
  inlineAttachments,
  contentOperationRef,
  setLoadedHtml,
  setError,
}: Options) {
  const [loadingImagesFor, setLoadingImagesFor] = useState<number>();
  const remoteImageBudgetRef = useRef<
    { messageKey: string; bytes: number; pixels: number } | undefined
  >(undefined);
  const messageId = message?.id;
  const loadingImages = loadingImagesFor === messageId;

  async function loadImages() {
    if (!sanitized || loadingImages || !messageId) return;
    setLoadingImagesFor(messageId);
    const targetId = messageId;
    const operation = ++contentOperationRef.current;
    try {
      const doc = new DOMParser().parseFromString(
        currentLoadedHtml ?? sanitized.html,
        "text/html",
      );
      const images = [
        ...doc.querySelectorAll<HTMLImageElement>("img[data-remote-src]"),
      ].slice(0, 60);
      const messageKey = `${message?.accountId ?? ""}:${targetId}`;
      let budget = remoteImageBudgetRef.current;
      if (!budget || budget.messageKey !== messageKey) {
        budget = { messageKey, bytes: 0, pixels: 0 };
        remoteImageBudgetRef.current = budget;
      }
      let loadedBytes = budget.bytes;
      let loadedPixels = budget.pixels;
      for (const image of images) {
        if (contentOperationRef.current !== operation) break;
        const url = image.dataset.remoteSrc;
        if (!url) continue;
        const maxBytes = MAX_MESSAGE_REMOTE_IMAGE_BYTES - loadedBytes;
        const maxPixels = MAX_MESSAGE_REMOTE_IMAGE_PIXELS - loadedPixels;
        if (maxBytes <= 0 || maxPixels <= 0) {
          image.dataset.imageBudgetBlocked = "true";
          image.alt = strings.reader.imagePreviewLimit;
          continue;
        }
        try {
          const removeRemoteSource = await withRemoteImageSlot(
            async () => {
              const result = await api.fetchRemoteImage(
                url,
                maxBytes,
                maxPixels,
              );
              if (contentOperationRef.current !== operation) return undefined;
              if (result.status === "blocked") {
                image.dataset.contentBlocked = "true";
                image.alt = strings.reader.filteredImage;
              } else if (result.status === "reportedThreat") {
                image.dataset.threatBlocked = "true";
                image.alt = strings.reader.threatImage;
              } else if (
                isImageDataUrl(result.dataUrl) &&
                Number.isSafeInteger(result.byteCount) &&
                result.byteCount > 0 &&
                result.byteCount <= maxBytes &&
                Number.isSafeInteger(result.pixelCount) &&
                result.pixelCount > 0 &&
                result.pixelCount <= maxPixels
              ) {
                loadedBytes += result.byteCount;
                loadedPixels += result.pixelCount;
                remoteImageBudgetRef.current = {
                  messageKey,
                  bytes: loadedBytes,
                  pixels: loadedPixels,
                };
                image.src = result.dataUrl;
                image.classList.remove("remote-image-blocked");
              } else {
                // Reject IPC responses outside the operation's remaining budget.
                image.dataset.imageBudgetBlocked = "true";
                image.alt = strings.reader.imagePreviewLimit;
                return false;
              }
              return true;
            },
            () => contentOperationRef.current === operation,
          );
          if (removeRemoteSource === undefined) break;
          if (removeRemoteSource) image.removeAttribute("data-remote-src");
        } catch {
          // Keep placeholders on individual image errors for retry.
        }
      }
      if (message && contentOperationRef.current === operation)
        await hydrateInlineImages(
          doc,
          message.accountId,
          message.id,
          inlineAttachments,
          () => contentOperationRef.current === operation,
        );
      if (message && contentOperationRef.current === operation)
        setLoadedHtml({
          messageId: message.id,
          html: doc.body.innerHTML,
          sourceHtml: sanitized?.html,
          remoteAttempted: true,
        });
    } catch (cause) {
      if (contentOperationRef.current === operation) setError(errorText(cause));
    } finally {
      setLoadingImagesFor((current) =>
        current === targetId ? undefined : current,
      );
    }
  }

  return { loadImages, loadingImages };
}
