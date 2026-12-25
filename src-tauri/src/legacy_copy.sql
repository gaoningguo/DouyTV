
-- The original tables stay available for fields with no current equivalent.
INSERT INTO book_shelf(item_key,source_id,source_name,book_id,title,author,cover,format,
  acquisition_href,progress_percent,last_read_time,last_locator_type,last_locator_value,last_chapter_title,save_time)
SELECT s.source_id || ':' || s.book_id,s.source_id,s.source_id,s.book_id,s.title,s.author,s.cover,
  CASE WHEN p.locator_type='pdf-page' THEN 'pdf' WHEN p.locator_type='epub-cfi' THEN 'epub' END,
  CASE WHEN json_valid(s.acquisition_links) THEN json_extract(s.acquisition_links,'$[0].href') END,
  coalesce(p.percent,0),p.updated_at,p.locator_type,p.locator_value,p.chapter_title,s.saved_at
FROM legacy_book_shelf s LEFT JOIN book_progress p USING(source_id,book_id);

INSERT INTO book_history(item_key,source_id,source_name,book_id,title,author,cover,format,
  acquisition_href,locator_type,locator_value,progress_percent,chapter_title,save_time)
SELECT p.source_id || ':' || p.book_id,p.source_id,p.source_id,p.book_id,coalesce(s.title,p.book_id),
  s.author,s.cover,CASE WHEN p.locator_type='pdf-page' THEN 'pdf' ELSE 'epub' END,
  s.acquisition_href,p.locator_type,p.locator_value,p.percent,p.chapter_title,p.updated_at
FROM book_progress p LEFT JOIN book_shelf s USING(source_id,book_id);

INSERT INTO manga_shelf(item_key,source_id,source_name,manga_id,title,cover,author,status,last_chapter_id,last_chapter_name,save_time)
SELECT source_id || ':' || manga_id,source_id,source_id,manga_id,title,cover,author,status,last_chapter_id,last_chapter_name,saved_at
FROM legacy_manga_shelf;

-- The current reader keeps a single resume position per manga, not per chapter.
INSERT INTO manga_history(item_key,source_id,source_name,manga_id,title,cover,chapter_id,chapter_name,page_index,page_count,save_time)
SELECT h.source_id || ':' || h.manga_id,h.source_id,h.source_id,h.manga_id,coalesce(s.title,h.manga_id),s.cover,
  h.chapter_id,coalesce(h.chapter_name,h.chapter_id),h.page_index,h.page_count,h.updated_at
FROM (SELECT *,row_number() OVER (PARTITION BY source_id,manga_id ORDER BY updated_at DESC,rowid DESC) AS pos
      FROM legacy_manga_history) h LEFT JOIN manga_shelf s USING(source_id,manga_id)
WHERE h.pos=1;
