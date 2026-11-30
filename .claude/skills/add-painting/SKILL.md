---
name: add-painting
description: Add a painting to smert's artwork catalogue by name, for when the admin's Wikipedia/Wikidata import fails or gets the metadata wrong. Identifies the painting, works out artist, title and year, finds a high-resolution image of it, then fills in and submits the manual artwork form on the smert admin page. Use when the user runs /add-painting or asks to add a painting to smert by name.
argument-hint: <painting name, optionally with the artist> [local]
---

# Add a painting to smert

The user gives a painting's name: `$ARGUMENTS`. Add it to the catalogue through
the admin page's manual artwork form, with correct metadata and the best image
you can find. The user invoking this skill is their go-ahead to submit the form
once the painting is identified without doubt.

## How the form works

- Admin page: `http://dx63m4krbosa1k4t6nitmay6.167.233.56.221.sslip.io/admin`
  (the live server). If the arguments include `local`, use
  `http://localhost:1212/admin` instead. No login.
- Artwork tab, second form (`POST /admin/artworks`, below the "Paste a Wikipedia
  or Wikidata link" row). Fields, all required: **URL**, **Artist**, **Work**,
  **Date**.
- There is no file upload. **URL** must be a direct image link: the server
  fetches it itself with a plain GET (no cookies, browser-like user agent),
  rejects anything over **64 MB**, and stores what it receives as the original.
- Entries can't be edited afterwards. A mistake means deleting the entry and
  adding it again, so get it right before submitting.
- On success the page returns to `/admin#artworks` with the new entry at the top
  of the list. On failure a red toast shows the error (it fades after 4 s and is
  also in the `?error=` query of the URL it redirected to).

## 1. Identify the painting

Search (Wikipedia, Wikidata, museum sites) until you know the exact work: artist,
title, year, and the collection that holds it. Many titles are shared ("The
Annunciation", "Self-Portrait", "Madonna and Child", the several versions of a
subject an artist painted). If more than one work plausibly matches what the
user typed, ask with AskUserQuestion, naming each candidate with artist, year
and museum. Don't guess.

## 2. Check the catalogue and settle the metadata

Fetch the admin page (`curl -s <admin URL>`) and read the artwork list
(`artwork-title` and `artwork-meta` spans) and the `artist-list` datalist.

- **Already there?** If the work is already in the list, stop and tell the user.
- **Artist**: if the artist is already in the catalogue, reuse their spelling
  exactly as it appears there, so the admin's artist filter groups them. If the
  catalogue holds two spellings of the same artist, use the more common one and
  mention the inconsistency to the user. Otherwise use the name English
  Wikipedia titles the artist's article with ("Raphael", "Pieter Bruegel the
  Elder", "Jean-Léon Gérôme"), with the accents.
- **Work**: the title the painting is best known by in English, as on its
  English Wikipedia article or the holding museum's site. No artist name or year
  inside it.
- **Date**: a single year, digits only, like every existing entry: the year of
  completion. For a span ("1503–1519") use the final year; for "c. 1665" use
  1665. BC dates as "44 BC".

When sources disagree on a year or title, prefer the holding museum's
catalogue entry.

## 3. Find a high-resolution image

The image becomes the user's 4K desktop wallpaper, so resolution matters. Aim for
a long edge of **3000 px or more**; accept down to about 2000 px only when
nothing better exists, and say so. The image must show the whole painting, not
a detail or crop, without the frame, wall or gallery around it, without a
watermark, and with faithful colour (prefer the museum's own photograph or a
Google Art Project scan over a tourist photo).

Look in this order and stop at the first source that meets the bar:

1. **Wikimedia Commons.** Search the File namespace and read each candidate's
   size:
   ```bash
   curl -s -A 'smert-skill/0.1' 'https://commons.wikimedia.org/w/api.php?action=query&format=json&generator=search&gsrnamespace=6&gsrlimit=20&gsrsearch=<URL-encoded artist + title>&prop=imageinfo&iiprop=size|mime|url'
   ```
   Also look at the painting's Wikidata image (P18) and its Commons category.
   Use the URL form the importer uses:
   `https://commons.wikimedia.org/wiki/Special:FilePath/<URL-encoded file name>?width=3840`
   (Commons serves the original when it is narrower than 3840 px).
2. **The holding museum's open-access image.** Many publish full-resolution
   files or IIIF servers: the Met (`collectionapi.metmuseum.org`, `primaryImage`),
   Art Institute of Chicago (IIIF `https://www.artic.edu/iiif/2/<image_id>/full/3000,/0/default.jpg`),
   Rijksmuseum, National Gallery of Art (IIIF), Getty, Nationalmuseum,
   SMK, Paris Musées, Yale Center for British Art and others. Ask a IIIF server
   for `full/3000,` or `full/max` rather than a small default size.
3. **Other reputable sources** (Google Arts & Culture is tiled and unusable
   here; skip it). Never use a stock-photo or print-shop site, or anything
   watermarked.

### Check the chosen URL before using it

Check the URL the server will fetch, exactly as you'll paste it:

```bash
curl -sIL -A 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36' '<url>'
```

The final response must be `200` with an `image/*` content type and a length
under 64 MB. Then download it into a new, empty folder in the scratchpad, read
its size with `sips -g pixelWidth -g pixelHeight`, make a preview with
`sips -Z 1000 <file> --out <preview>.jpg`, and look at the preview with Read to
confirm it is the right painting, whole, unframed and clean. If the file is over
64 MB, ask the source for a smaller width (e.g. `?width=3000` on Commons).

If no usable image exists anywhere, stop and tell the user what you found
instead of adding a poor one.

## 4. Fill in and submit the form

Use the user's preferred browser (Claude in Chrome; load the
`anthropic-skills:chrome-browser` skill first, or the built-in browser if Chrome
is unavailable). Open the admin page, open the **Artwork** tab, and fill the
manual form: URL, Artist, Work, Date. Click that form's **Add** button, not the
one on the link-import row above it. The server downloads the image before
answering, so the submit can take several seconds.

## 5. Verify

- The page is back on `/admin#artworks` with no error toast, and the new entry
  is first in the list with the right title, artist and year.
- Fetch the stored image from the entry's link (`/images/<id>/<name>`) and check
  its pixel size with `sips` matches what you chose.

If the toast shows an error: `HTTP 403`/`404` means the server couldn't fetch the
URL (pick another source or URL form); a size-limit error means ask for a smaller
width. Retry with the fix. If an entry went in wrong, tell the user and ask
before deleting it.

## 6. Report

Tell the user, briefly: the work, artist and year you entered; where the image
came from (with its source page link) and its pixel size; and any judgement call
you made (disputed date, alternative title, artist spelling, a lower-resolution
image than hoped).
