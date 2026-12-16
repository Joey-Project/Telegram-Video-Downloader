# -*- coding: utf-8 -*-

# Copyright 2016-2026 Mike Fährmann
#
# This program is free software; you can redistribute it and/or modify
# it under the terms of the GNU General Public License version 2 as
# published by the Free Software Foundation.

"""Extractors for https://x.com/"""

from .common import Extractor, Message, Dispatch
from .. import text, util, dt
import itertools
import random

BASE_PATTERN = (r"(?:https?://)?(?:www\.|mobile\.)?"
                r"(?:(?:[fv]x)?twitter|(?:fix(?:up|v))?x)\.com")
USER_PATTERN = BASE_PATTERN + r"/([^/?#]+)"


class TwitterExtractor(Extractor):
    """Base class for twitter extractors"""
    category = "twitter"
    directory_fmt = ("{category}", "{user[name]}")
    filename_fmt = "{tweet_id}_{num}.{extension}"
    archive_fmt = "{tweet_id}_{retweet_id}_{num}"
    cookies_domain = ".x.com"
    cookies_names = ("auth_token",)
    root = "https://x.com"
    browser = "firefox"

    def __init__(self, match):
        Extractor.__init__(self, match)
        self.user = match[1]

    def _init(self):
        self.metadata_user = self.config("metadata-user", False)
        self.showreplies = self.config("showreplies", True)
        self.unavailable = self.config("unavailable", False)
        self.showmore = self.config("showmore", True)
        self.textonly = self.config("text-tweets", False)
        self.retweets = self.config("retweets", False)
        self.replies = self.config("replies", True)
        self.twitpic = self.config("twitpic", False)
        self.pinned = self.config("pinned", False)
        self.quoted = self.config("quoted", False)
        self.quoted_expand = self.quoted and self.config("quoted-expand", True)
        self.ads = self.config("ads", False)
        self.cards = self.config("cards", False)
        self.cards_blacklist = self.config("cards-blacklist")
        self.videos_files = self.config("videos", True)
        self.videos_previews = self.config("previews", False)
        self.videos_ytdl = (self.videos_files == "ytdl")
        self.videos = (self.videos_files or self.videos_previews)

        if not self.config("transform", True):
            self._transform_community = \
                self._transform_tweet = \
                self._transform_user = util.identity

        self.articles = articles = self.config("articles", True)
        if articles:
            if articles.__class__ is str:
                articles = articles.split(",")
            elif articles.__class__ is not list:
                articles = {"meta", "cover", "media"}
            self._article_doc = ("doc" in articles or "document" in articles)
            self._article_html = ("html" in articles)
            self._article_meta = ("meta" in articles or "metadata" in articles)
            self._article_cover = ("cover" in articles)
            self._article_media = ("media" in articles)

        self.api = TwitterAPI(self)
        self._cursor = None
        self._user = None
        self._user_obj = None
        self._user_cache = {}
        self._init_sizes()

    def _init_sizes(self):
        size = self.config("size")
        if size is None:
            self._size_image = "orig"
            self._size_fallback = ("4096x4096", "large", "medium", "small")
        else:
            if size.__class__ is str:
                size = size.split(",")
            self._size_image = size[0]
            self._size_fallback = size[1:]

    def items(self):
        self.login()
        seen_tweets = set() if self.config("unique", True) else None

        if self.twitpic:
            self._find_twitpic = text.re(
                r"https?(://twitpic\.com/(?!photos/)\w+)").findall

        tweets = self.tweets()
        if self.config("expand"):
            tweets = self._expand_tweets(tweets)
        for tweet in tweets:

            if "legacy" in tweet:
                data = tweet["legacy"]
            else:
                data = tweet

            if not self.retweets and "retweeted_status_id_str" in data:
                self.log.debug("Skipping %s (retweet)", data["id_str"])
                continue
            if not self.quoted and "quoted_by_id_str" in data:
                self.log.debug("Skipping %s (quoted tweet)", data["id_str"])
                continue
            if "in_reply_to_user_id_str" in data and (
                not self.replies or (
                    self.replies == "self" and
                    data["user_id_str"] !=
                    (self._user_obj["rest_id"] if self._user else
                     data["in_reply_to_user_id_str"])
                )
            ):
                self.log.debug("Skipping %s (reply)", data["id_str"])
                continue

            if seen_tweets is not None:
                if data["id_str"] in seen_tweets:
                    self.log.debug(
                        "Skipping %s (previously seen)", data["id_str"])
                    continue
                seen_tweets.add(data["id_str"])

            if "withheld_scope" in data:
                txt = data.get("full_text") or data.get("text") or ""
                self.log.warning("'%s' (%s)", txt, data["id_str"])

            files = self._extract_files(data, tweet)
            if not files and not self.textonly:
                continue

            tdata = self._transform_tweet(tweet)
            tdata["count"] = len(files)
            yield Message.Directory, "", tdata

            tdata.pop("source_id", None)
            tdata.pop("source_user", None)
            tdata.pop("sensitive_flags", None)

            for tdata["num"], file in enumerate(files, 1):
                file.update(tdata)
                url = file.pop("url")
                if "extension" not in file:
                    text.nameext_from_url(url, file)
                yield Message.Url, url, file

    def _extract_files(self, data, tweet):
        files = []

        if "extended_entities" in data:
            try:
                self._extract_media(
                    data, data["extended_entities"]["media"], files)
            except Exception as exc:
                self.log.traceback(exc)
                self.log.warning(
                    "%s: Error while extracting media files (%s: %s)",
                    data["id_str"], exc.__class__.__name__, exc)

        if self.cards and "card" in tweet:
            try:
                tweet["id_str"] = data["id_str"]
                self._extract_card(tweet, files)
            except Exception as exc:
                self.log.traceback(exc)
                self.log.warning(
                    "%s: Error while extracting Card files (%s: %s)",
                    data["id_str"], exc.__class__.__name__, exc)

        if self.articles and "article" in tweet:
            try:
                self._extract_article(tweet, files)
            except Exception as exc:
                self.log.traceback(exc)
                self.log.warning(
                    "%s: Error while processing article data (%s: %s)",
                    data["id_str"], exc.__class__.__name__, exc)

        if self.twitpic:
            try:
                self._extract_twitpic(data, files)
            except Exception as exc:
                self.log.traceback(exc)
                self.log.warning(
                    "%s: Error while extracting TwitPic files (%s: %s)",
                    data["id_str"], exc.__class__.__name__, exc)

        return files

    def _extract_media(self, tweet, entities, files):
        flags_tweet = None
        num_ytdl = 0

        for media in entities:

            if "sensitive_media_warning" in media:
                flags_media = media["sensitive_media_warning"]

                flags = []
                if "adult_content" in flags_media:
                    flags.append("Nudity")
                if "other" in flags_media:
                    flags.append("Sensitive")
                if "graphic_violence" in flags_media:
                    flags.append("Violence")

                if flags_tweet is None:
                    flags_tweet = set(flags)
                else:
                    flags_tweet.update(flags)
                flags_media = flags
            else:
                flags_media = ()

            if "ext_media_availability" in media:
                ext = media["ext_media_availability"]
                if ext.get("status") == "Unavailable":
                    self.log.warning("Media unavailable (%s - '%s')",
                                     tweet["id_str"], ext.get("reason"))
                    if not self.unavailable:
                        continue

            if "video_info" in media:
                if self.videos_ytdl:
                    url = (f"ytdl:{self.root}/i/web/status/"
                           f"{tweet.get('id_str') or tweet['rest_id']}")
                    file = {"url": url, "extension": "mp4",
                            "_ytdl_index": num_ytdl}
                    num_ytdl += 1
                elif self.videos_files:
                    video_info = media["video_info"]
                    variant = max(
                        video_info["variants"],
                        key=lambda v: v.get("bitrate", 0),
                    )
                    file = {
                        "url"     : variant["url"],
                        "bitrate" : variant.get("bitrate", 0),
                        "duration": video_info.get(
                            "duration_millis", 0) / 1000,
                    }
                else:
                    file = None

                if file is not None:
                    file["type"] = media.get("type")
                    file["width"] = media["original_info"].get("width", 0)
                    file["height"] = media["original_info"].get("height", 0)
                    file["description"] = media.get("ext_alt_text")
                    file["sensitive_flags"] = flags_media
                    self._extract_media_source(file, media)
                    files.append(file)

                if not self.videos_previews:
                    continue
                media["type"] = "preview"

            if "media_url_https" in media:
                url = media["media_url_https"]
                if url[-4] == ".":
                    base, _, fmt = url.rpartition(".")
                    base = f"{base}?format={fmt}&name="
                else:
                    base = url.rpartition("=")[0] + "="
                file = text.nameext_from_url(url, {
                    "url"      : base + self._size_image,
                    "_fallback": self._image_fallback(base),
                })
            else:
                files.append({"url": media["media_url"]})
                continue

            file["type"] = media.get("type")
            file["width"] = media["original_info"].get("width", 0)
            file["height"] = media["original_info"].get("height", 0)
            file["description"] = media.get("ext_alt_text")
            file["sensitive_flags"] = flags_media
            self._extract_media_source(file, media)
            files.append(file)

        tweet["sensitive_flags"] = \
            () if flags_tweet is None else sorted(flags_tweet)

    def _extract_media_source(self, dest, media):
        dest["source_id"] = 0

        if "source_status_id_str" in media:
            try:
                dest["source_id"] = text.parse_int(
                    media["source_status_id_str"])
                dest["source_user"] = self._transform_user(
                    media["additional_media_info"]["source_user"]
                    ["user_results"]["result"])
            except Exception:
                pass

    def _image_fallback(self, base):
        for fmt in self._size_fallback:
            yield base + fmt

    def _extract_components(self, tweet, data, files):
        for component_id in data["components"]:
            com = data["component_objects"][component_id]
            for conv in com["data"].get("conversation_preview") or ():
                for url in conv.get("mediaUrls") or ():
                    files.append({"url": url})

    def _extract_card(self, tweet, files):
        card = tweet["card"]
        if "legacy" in card:
            card = card["legacy"]

        try:
            name = card["name"].rpartition(":")[2]
            bvals = card["binding_values"]
        except Exception:
            self.log.debug("%s: Ignoring external card (%s)",
                           tweet["id_str"], card.get("rest_id"))
            return

        if bvals.__class__ is list:
            bvals = {bval["key"]: bval["value"]
                     for bval in card["binding_values"]}

        if cbl := self.cards_blacklist:
            if name in cbl:
                return
            if "vanity_url" in bvals:
                domain = bvals["vanity_url"]["string_value"]
                if domain in cbl or name + ":" + domain in cbl:
                    return

        if name in {"summary", "summary_large_image"}:
            for prefix in ("photo_image_full_size_",
                           "summary_photo_image_",
                           "thumbnail_image_"):
                for size in ("original", "x_large", "large", "small"):
                    key = prefix + size
                    if key in bvals:
                        value = bvals[key].get("image_value")
                        if value and "url" in value:
                            base, sep, size = value["url"].rpartition("&name=")
                            if sep:
                                base += sep
                                value["url"] = base + self._size_image
                                value["_fallback"] = self._image_fallback(base)
                            files.append(value)
                            return
        elif name == "unified_card":
            data = util.json_loads(bvals["unified_card"]["string_value"])
            if "media_entities" in data:
                self._extract_media(
                    tweet, data["media_entities"].values(), files)
            if "component_objects" in data:
                self._extract_components(tweet, data, files)
            return
        elif name == "poll_choice_images":
            for i in range(1, 100):
                key = f"choice{i}_image_original"
                if key not in bvals:
                    break
                value = bvals[key].get("image_value")
                if value and "url" in value:
                    base, sep, size = value["url"].rpartition("&name=")
                    if sep:
                        base += sep
                        value["url"] = base + self._size_image
                        value["_fallback"] = self._image_fallback(base)
                    files.append(value)
            return

        if self.cards == "ytdl":
            tweet_id = tweet.get("rest_id") or tweet["id_str"]
            url = f"ytdl:{self.root}/i/web/status/{tweet_id}"
            files.append({"url": url})

    def _extract_article(self, tweet, files):
        article = tweet["article"]["article_results"]["result"]

        if "media_entities" not in article and self._article_media or \
                "content_state" not in article and (
                self._article_html or self._article_doc):
            tid = tweet["legacy"]["conversation_id_str"]
            tweet = next(self.api.tweet_detail(tid))
            article = tweet["article"]["article_results"]["result"]

        if self._article_meta:
            tweet["article"] = {
                "id": article.get("rest_id"),
                "title": article.get("title"),
                "date": self.parse_timestamp(
                    (m := article.get("metadata")) and
                    m.get("first_published_at_secs")),
                "date_updated": self.parse_timestamp(
                    (m := article.get("lifecycle_state")) and
                    m.get("modified_at_secs")),
            }
        if self._article_html:
            html = self.utils("article").to_html(article)
            if "article" not in tweet:
                tweet["article"] = {}
            tweet["article"]["html"] = "".join(html)
        else:
            html = None
        if self._article_doc:
            doc = self.utils("article").to_document(article, html)
            files.append({
                "url"      : "text:" + "".join(doc),
                "type"     : "article:html",
                "extension": "htm",
            })
        if self._article_cover:
            if media := article.get("cover_media"):
                files.append(self._extract_article_media(media, "cover"))
        if self._article_media:
            for media in article["media_entities"]:
                files.append(self._extract_article_media(media, "image"))

    def _extract_article_media(self, media, type):
        info = media["media_info"]

        if "duration_millis" in info:
            preview = info["preview_image"]
            variant = max(info["variants"],
                          key=lambda v: v.get("bit_rate", 0))
            return {
                "url"      : variant["url"],
                "bitrate"  : variant.get("bit_rate"),
                "duration" : info["duration_millis"] / 1000,
                "width"    : preview["original_img_width"],
                "height"   : preview["original_img_height"],
                "media_id" : media["media_id"],
                "media_key": media["media_key"],
                "type"     : "article:video",
            }

        url = info["original_img_url"]
        if url[-4] == ".":
            base, _, fmt = url.rpartition(".")
            base = f"{base}?format={fmt}&name="
        else:
            base = url.rpartition("=")[0] + "="

        return {
            "url"      : base + self._size_image,
            "_fallback": self._image_fallback(base),
            "width"    : info["original_img_width"],
            "height"   : info["original_img_height"],
            "media_id" : media["media_id"],
            "media_key": media["media_key"],
            "type"     : "article:" + type,
        }

    def _extract_twitpic(self, tweet, files):
        urls = {}

        # collect URLs from entities
        for url in tweet["entities"].get("urls") or ():
            url = url.get("expanded_url") or url.get("url") or ""
            if not url or "//twitpic.com/" not in url or "/photos/" in url:
                continue
            if url.startswith("http:"):
                url = "https" + url[4:]
            urls[url] = None

        # collect URLs from text
        for url in self._find_twitpic(
                tweet.get("full_text") or tweet.get("text") or ""):
            urls["https" + url] = None

        # extract actual URLs
        for url in urls:
            response = self.request(url, fatal=False)
            if response.status_code >= 400:
                continue
            if url := text.extr(
                    response.text, 'name="twitter:image" value="', '"'):
                files.append({"url": url})

    def _transform_tweet(self, tweet):
        legacy = tweet["legacy"] if "legacy" in tweet else tweet
        tweet_id = int(legacy["id_str"])

        if "author" in tweet:
            author = tweet["author"]
        elif "core" in tweet:
            try:
                author = tweet["core"]["user_results"]["result"]
            except KeyError:
                self.log.warning("%s: Missing 'author' data", tweet_id)
                author = util.NONE
        else:
            author = tweet["user"]
        author = self._transform_user(author)

        if tweet_id >= 300_000_000_000_000:
            date = self._tweetid_to_datetime(tweet_id)
        else:
            try:
                date = dt.parse(
                    legacy["created_at"], "%a %b %d %H:%M:%S %z %Y")
            except Exception:
                date = dt.NONE
        source = tweet.get("source")

        tget = legacy.get
        tdata = {
            "tweet_id"      : tweet_id,
            "retweet_id"    : text.parse_int(
                tget("retweeted_status_id_str")),
            "quote_id"      : text.parse_int(
                tget("quoted_by_id_str")),
            "quoted_id"     : text.parse_int(
                tget("quoted_status_id_str")),
            "reply_id"      : text.parse_int(
                tget("in_reply_to_status_id_str")),
            "conversation_id": text.parse_int(
                tget("conversation_id_str")),
            "source_id"     : 0,
            "date"          : date,
            "author"        : author,
            "user"          : self._user or (
                self._transform_user(tweet["user"])
                if "user" in tweet else author),
            "lang"          : legacy["lang"],
            "source"        : text.extr(source, ">", "<") if source else "",
            "sensitive"     : tget("possibly_sensitive"),
            "sensitive_flags": tget("sensitive_flags"),
            "favorite_count": tget("favorite_count"),
            "quote_count"   : tget("quote_count"),
            "reply_count"   : tget("reply_count"),
            "retweet_count" : tget("retweet_count"),
            "bookmark_count": tget("bookmark_count"),
            "ai_generated"  : None,
        }

        if "views" in tweet:
            try:
                tdata["view_count"] = int(tweet["views"]["count"])
            except Exception:
                tdata["view_count"] = 0
        else:
            tdata["view_count"] = 0

        if "note_tweet" in tweet:
            note = tweet["note_tweet"]["note_tweet_results"]["result"]
            content = note["text"]
            entities = note["entity_set"]
        else:
            content = tget("full_text") or tget("text") or ""
            entities = legacy["entities"]

        if "author_community_relationship" in tweet:
            tdata["community"] = self._transform_community(
                tweet["author_community_relationship"]
                ["community_results"]["result"])

        if hashtags := entities.get("hashtags"):
            tdata["hashtags"] = [t["text"] for t in hashtags]

        if mentions := entities.get("user_mentions"):
            tdata["mentions"] = [{
                "id": text.parse_int(u["id_str"]),
                "name": u["screen_name"],
                "nick": u["name"],
            } for u in mentions]

        content = text.unescape(content)
        if urls := entities.get("urls"):
            for url in urls:
                try:
                    content = content.replace(url["url"], url["expanded_url"])
                except KeyError:
                    pass
        txt, _, tco = content.rpartition(" ")
        tdata["content"] = txt if tco.startswith("https://t.co/") else content

        if "pinned" in tweet:
            tdata["pinned"] = True
        if "birdwatch_pivot" in tweet:
            try:
                tdata["birdwatch"] = \
                    tweet["birdwatch_pivot"]["subtitle"]["text"]
            except KeyError:
                self.log.debug("Unable to extract 'birdwatch' note from %s",
                               tweet["birdwatch_pivot"])
        if "content_disclosure" in tweet:
            try:
                tdata["ai_generated"] = (
                    tweet["content_disclosure"]["ai_generated_disclosure"]
                    ["has_ai_generated_media"])
            except KeyError:
                pass
        if "article" in tweet:
            tdata["article"] = tweet["article"]
        if "in_reply_to_screen_name" in legacy:
            tdata["reply_to"] = legacy["in_reply_to_screen_name"]
        if "quoted_by" in legacy:
            tdata["quote_by"] = legacy["quoted_by"]
        if "extended_entities" in legacy and (
                media := legacy["extended_entities"].get("media")):
            self._extract_media_source(tdata, media[0])
        if tdata["retweet_id"]:
            tdata["content"] = f"RT @{author.get('name')}: {tdata['content']}"
            tdata["date_original"] = self._tweetid_to_datetime(
                tdata["retweet_id"])

        return tdata

    def _transform_community(self, com):
        try:
            cid = com.get("id_str") or com["rest_id"]
        except KeyError:
            return {}

        try:
            return self._user_cache[f"C#{cid}"]
        except KeyError:
            pass

        admin = creator = banner = None
        try:
            if results := com.get("admin_results"):
                admin = results["result"]["core"]["screen_name"]
        except Exception:
            pass
        try:
            if results := com.get("creator_results"):
                creator = results["result"]["core"]["screen_name"]
        except Exception:
            pass
        try:
            if results := com.get("custom_banner_media"):
                banner = results["media_info"]["original_img_url"]
        except Exception:
            pass

        self._user_cache[f"C#{cid}"] = cdata = {
            "id": text.parse_int(cid),
            "name": com.get("name"),
            "description": com.get("description"),
            "date": dt.parse_ts(com.get("created_at", 0) / 1000),
            "nsfw": com.get("is_nsfw"),
            "role": com.get("role"),
            "member_count": com.get("member_count"),
            "rules": [rule["name"] for rule in com.get("rules", ())],
            "admin"  : admin,
            "creator": creator,
            "banner" : banner,
        }

        return cdata

    def _transform_user(self, user):
        try:
            uid = user.get("rest_id") or user["id_str"]
        except KeyError:
            # private/invalid user (#4349)
            return {}

        try:
            return self._user_cache[uid]
        except KeyError:
            pass

        if "relationship_counts" in user:
            core = user["core"]
            rels = user["relationship_counts"]
            twts = user["tweet_counts"]

            self._user_cache[uid] = udata = {
                "id"              : text.parse_int(uid),
                "name"            : core.get("screen_name"),
                "nick"            : core.get("name"),
                "date"            : dt.parse(
                    core.get("created_at"), "%a %b %d %H:%M:%S %z %Y"),
                "location"        : user["location"].get("location"),
                "verified"        : user["verification"].get("verified"),
                "protected"       : user["privacy"].get("protected"),
                "profile_image"   : (u := user.get("avatar")) and u.get(
                    "image_url", "").replace("_normal.", "."),
                "profile_banner"  : (u := user.get("banner")) and u.get(
                    "image_url", ""),
                "favourites_count": (u := user.get("action_counts")) and u.get(
                    "favorites_count"),
                "followers_count" : rels.get("followers"),
                "following_count" : rels.get("following"),
                "media_count"     : twts.get("media_tweets"),
                "statuses_count"  : twts.get("tweets"),
            }

            if (u := user.get("websites")) and (url := u.get("url")):
                udata["url"] = url

            bio = user["profile_bio"]
            descr = bio.get("description", "")
            if entities := bio.get("entities"):
                if urls := entities["description"].get("urls"):
                    for url in urls:
                        try:
                            descr = descr.replace(
                                url["url"], url["expanded_url"])
                        except KeyError:
                            pass
            udata["description"] = descr

        else:
            # legacy user profile
            if "core" in user:
                user.update(user["core"])
                user.update(user["legacy"])
                user.update(user["privacy"])
                user.update(user["location"])
                user.update(user["verification"])
                if u := user.get("avatar"):
                    user["profile_image_url_https"] = u.get("image_url")

            uget = user.get
            self._user_cache[uid] = udata = {
                "id"              : text.parse_int(uid),
                "name"            : uget("screen_name"),
                "nick"            : uget("name"),
                "date"            : dt.parse(
                    uget("created_at"), "%a %b %d %H:%M:%S %z %Y"),
                "location"        : uget("location"),
                "verified"        : uget("verified"),
                "protected"       : uget("protected"),
                "profile_image"   : uget(
                    "profile_image_url_https", "").replace("_normal.", "."),
                "profile_banner"  : uget("profile_banner_url", ""),
                "favourites_count": uget("favourites_count"),
                "followers_count" : uget("followers_count"),
                "friends_count"   : uget("friends_count"),
                "statuses_count"  : uget("statuses_count"),
                "url"             : uget("url"),
            }

            descr = uget("description", "")
            if entities := uget("entities"):
                if urls := entities["description"].get("urls"):
                    for url in urls:
                        try:
                            descr = descr.replace(
                                url["url"], url["expanded_url"])
                        except KeyError:
                            pass
            udata["description"] = descr

        if self.metadata_user:
            try:
                if (about := self.cache(self.api.user_about_account,
                                        udata["name"]).get("about_profile")):
                    udata["source"] = about.get("source")
                    udata["based_in"] = about.get("account_based_in")
                    udata["location_accurate"] = about.get("location_accurate")
                    udata["name_changes"] = (d := about.get(
                        "username_changes")) and d.get("count") or 0
                udata["friends_mutual"] = self.api.friends_following_list(
                    uid).get("total_count")
            except Exception as exc:
                self.log.traceback(exc)
                self.log.warning("u%s: Failed to extract extended user "
                                 "metadata (%s: %s)",
                                 uid, exc.__class__.__name__, exc)

        return udata

    def _assign_user(self, user):
        self._user_obj = user
        self._user = self._transform_user(user)

    def _users_result(self, users):
        userfmt = self.config("users")
        if not userfmt or userfmt == "user":
            cls = TwitterUserExtractor
            fmt = (self.root + "/i/user/{rest_id}").format_map
        elif userfmt == "timeline":
            cls = TwitterTimelineExtractor
            fmt = (self.root + "/id:{rest_id}/timeline").format_map
        elif userfmt == "media":
            cls = TwitterMediaExtractor
            fmt = (self.root + "/id:{rest_id}/media").format_map
        elif userfmt in {"tweets", "all"}:
            cls = TwitterTweetsExtractor
            fmt = (self.root + "/id:{rest_id}/tweets").format_map
        else:
            cls = None
            fmt = userfmt.format_map

        for user in users:
            user["_extractor"] = cls
            yield Message.Queue, fmt(user), user

    def _expand_tweets(self, tweets):
        seen = set()
        for tweet in tweets:
            obj = tweet["legacy"] if "legacy" in tweet else tweet
            cid = obj.get("conversation_id_str")
            if not cid:
                if cid is False:
                    yield tweet
                else:
                    tid = obj["id_str"]
                    self.log.warning(
                        "Unable to expand %s (no 'conversation_id')", tid)
                continue
            if cid in seen:
                self.log.debug(
                    "Skipping expansion of %s (previously seen)", cid)
                continue
            seen.add(cid)
            try:
                yield from self.api.tweet_detail(cid)
            except Exception:
                yield tweet

    def _make_tweet(self, user, url, id_str):
        return {
            "id_str": id_str,
            "conversation_id_str": False,
            "lang": None,
            "user": user,
            "source": "><",
            "entities": {},
            "extended_entities": {
                "media": [
                    {
                        "original_info": {},
                        "media_url": url,
                    },
                ],
            },
        }

    def _init_cursor(self):
        cursor = self.config("cursor", True)
        if not cursor:
            self._update_cursor = util.identity
        elif cursor.__class__ is str:
            return cursor

    def _update_cursor(self, cursor):
        self.log.debug("Cursor: %s", cursor)
        self._cursor = cursor
        return cursor

    def _tweetid_to_datetime(self, tweet_id):
        return dt.parse_ts(((tweet_id >> 22) + 1_288_834_974_657) / 1000)

    def metadata(self):
        """Return general metadata"""
        return {}

    def tweets(self):
        """Yield all relevant tweet objects"""

    def finalize(self, status):
        if status and self._cursor:
            self.log.info("Use '-o cursor=%s' to continue downloading "
                          "from the current position", self._cursor)

    def login(self):
        if self.cookies_check(self.cookies_names):
            return

        username, password = self._get_auth_info()
        if username:
            return self.cookies_update(self.cache(
                self._login_impl, username, password, _mem=False))

    def _login_impl(self, username, password):
        self.log.error("Login with username & password is no longer "
                       "supported. Use browser cookies instead.")
        return {}


class TwitterHomeExtractor(TwitterExtractor):
    """Extractor for Twitter home timelines"""
    subcategory = "home"
    pattern = BASE_PATTERN + r"/home(?:/fo(?:llowing|r[-_ ]?you()))?/?$"
    example = "https://x.com/home"

    def tweets(self):
        if self.groups[0] is None:
            return self.api.home_latest_timeline()
        return self.api.home_timeline()


class TwitterNotificationsExtractor(TwitterExtractor):
    """Extractor for Twitter notifications timelines"""
    subcategory = "notifications"
    pattern = BASE_PATTERN + r"/(?:notifications|i/timeline())"
    example = "https://x.com/i/timeline"

    def tweets(self):
        return self.api.notifications_devicefollow()


class TwitterSearchExtractor(TwitterExtractor):
    """Extractor for Twitter search results"""
    subcategory = "search"
    pattern = BASE_PATTERN + r"/search/?\?([^#]+)"
    example = "https://x.com/search?q=QUERY"

    def tweets(self):
        params = text.parse_query(self.user)
        self.kwdict["search"] = query = params.get("q")

        user = None
        for item in query.split():
            item = item.strip("()")
            if item.startswith("from:"):
                if user:
                    user = None
                    break
                else:
                    user = item[5:]

        if user is not None:
            try:
                self._assign_user(self.api.user_by_screen_name(user))
            except KeyError:
                pass

        return self.api.search_timeline(query, params.get("f"))


class TwitterHashtagExtractor(TwitterExtractor):
    """Extractor for Twitter hashtags"""
    subcategory = "hashtag"
    pattern = BASE_PATTERN + r"/hashtag/([^/?#]+)"
    example = "https://x.com/hashtag/NAME"

    def items(self):
        url = f"{self.root}/search?q=%23{self.user}"
        data = {"_extractor": TwitterSearchExtractor}
        yield Message.Queue, url, data


class TwitterUserExtractor(Dispatch, TwitterExtractor):
    """Extractor for a Twitter user"""
    pattern = (BASE_PATTERN + r"/(?:"
               r"([^/?#]+)/?(?:$|\?|#)"
               r"|i(?:/user/|ntent/user\?user_id=)(\d+))")
    example = "https://x.com/USER"

    def items(self):
        user, user_id = self.groups
        if user_id is not None:
            user = "id:" + user_id

        base = f"{self.root}/{user}/"
        return self._dispatch_extractors((
            (TwitterInfoExtractor       , base + "info"),
            (TwitterAvatarExtractor     , base + "photo"),
            (TwitterBackgroundExtractor , base + "header_photo"),
            (TwitterTimelineExtractor   , base + "timeline"),
            (TwitterTweetsExtractor     , base + "all"),
            (TwitterMediaExtractor      , base + "media"),
            (TwitterWithRepliesExtractor, base + "with_replies"),
            (TwitterRepostsExtractor    , base + "reposts"),
            (TwitterHighlightsExtractor , base + "highlights"),
            (TwitterArticlesExtractor   , base + "articles"),
        ), ("timeline",), (
            ("with-replies", "replies", None),
            ("tweets", "all"  , base + "all"),
            ("tweets", "posts", base + "posts"),
            ("media", "photos", base + "media?filter=photo"),
            ("media", "videos", base + "media?filter=video"),
        ))


class TwitterTimelineExtractor(TwitterExtractor):
    """Extractor for a Twitter user timeline"""
    subcategory = "timeline"
    pattern = USER_PATTERN + r"/timeline(?!\w)"
    example = "https://x.com/USER/timeline"

    def _init_cursor(self):
        if self._cursor:
            return self._cursor.partition("/")[2] or None
        return None

    def _update_cursor(self, cursor):
        if cursor:
            self._cursor = self._cursor_prefix + cursor
            self.log.debug("Cursor: %s", self._cursor)
        else:
            self._cursor = None
        return cursor

    def tweets(self):
        reset = False

        cursor = self.config("cursor", True)
        if not cursor:
            self._update_cursor = util.identity
        elif cursor.__class__ is str:
            self._cursor = cursor
        else:
            cursor = None

        if cursor:
            state = cursor.partition("/")[0]
            state, _, tweet_id = state.partition("_")
            state = text.parse_int(state, 1)
        else:
            state = 1

        if state <= 1:
            self._cursor_prefix = "1/"

            # yield initial batch of (media) tweets
            tweet = None
            for tweet in self._select_tweet_source()(self.user):
                yield tweet
            if tweet is None and not cursor:
                return
            tweet_id = tweet["rest_id"]

            state = reset = 2
        else:
            self.api._user_id(self.user)

        # build search query
        user = self._user
        try:
            name = user["name"]
        except KeyError:
            name = user["core"]["screen_name"]

        query = f"from:{name} max_id:{tweet_id}"
        if self.retweets:
            query += " include:retweets include:nativeretweets"

        if state <= 2:
            self._cursor_prefix = f"2_{tweet_id}/"
            if reset:
                self._cursor = self._cursor_prefix

            if not self.textonly:
                # check search threshold
                if (threshold := self.config("search-threshold", 700)) and \
                        (mc := (user.get("tweet_counts") or user).get(
                        "media_count")) and mc < threshold:
                    self.log.debug("%s: Skipping media search (%s < %s)",
                                   name, mc, threshold)
                    return

                # try to search for media-only tweets
                tweet = None
                for tweet in self.api.search_timeline(query + " filter:media"):
                    yield tweet
                if tweet is not None:
                    return self._update_cursor(None)

            state = reset = 3

        if state <= 3:
            # yield unfiltered search results
            self._cursor_prefix = f"3_{tweet_id}/"
            if reset:
                self._cursor = self._cursor_prefix

            yield from self.api.search_timeline(query)
            return self._update_cursor(None)

    def _select_tweet_source(self):
        strategy = self.config("strategy")
        if strategy is None or strategy == "auto":
            if self.retweets:
                return self.api.user_tweets_and_replies
            elif self.textonly:
                return self.api.user_original_timeline
            else:
                return self.api.user_media
        if strategy == "media":
            return self.api.user_media
        if strategy == "posts":
            return self.api.user_original_timeline
        if strategy in {"all", "tweets", "with_replies"}:
            return self.api.user_tweets_and_replies
        raise self.exc.AbortExtraction(f"Invalid strategy '{strategy}'")


class TwitterTweetsExtractor(TwitterExtractor):
    """Extractor for Tweets from a user's Posts timeline"""
    subcategory = "tweets"
    pattern = USER_PATTERN + r"/(all|tweets|posts)(?!\w)"
    example = "https://x.com/USER/all"

    def tweets(self):
        if self.groups[1] == "posts":
            return self.api.user_original_timeline(self.user)
        return self.api.user_tweets_and_replies(self.user)


class TwitterWithRepliesExtractor(TwitterExtractor):
    """Extractor for Tweets from a user's Replies timeline"""
    subcategory = "with-replies"
    pattern = USER_PATTERN + r"/(?:with_)?replies(?!\w)"
    example = "https://x.com/USER/with_replies"

    def tweets(self):
        self.replies = True
        return self.api.user_replies(self.user)


class TwitterRepostsExtractor(TwitterExtractor):
    """Extractor for Tweets from a user's Reposts timeline"""
    subcategory = "reposts"
    pattern = USER_PATTERN + r"/reposts(?!\w)"
    example = "https://x.com/USER/reposts"

    def tweets(self):
        if not self.retweets:
            self.retweets = True
        return self.api.user_reposts(self.user)


class TwitterHighlightsExtractor(TwitterExtractor):
    """Extractor for Tweets from a user's Highlights timeline"""
    subcategory = "highlights"
    pattern = USER_PATTERN + r"/highlights(?!\w)"
    example = "https://x.com/USER/highlights"

    def tweets(self):
        return self.api.user_highlights(self.user)


class TwitterArticlesExtractor(TwitterExtractor):
    """Extractor for Tweets from a user's Articles timeline"""
    subcategory = "articles"
    pattern = USER_PATTERN + r"/articles(?!\w)"
    example = "https://x.com/USER/articles"

    def tweets(self):
        return self.api.user_articles(self.user)


class TwitterMediaExtractor(TwitterExtractor):
    """Extractor for Tweets from a user's Media timeline"""
    subcategory = "media"
    pattern = USER_PATTERN + r"/media(?:/?\?filter=([^&#]+))?(?!\w)"
    example = "https://x.com/USER/media"

    def tweets(self):
        if filter := self.groups[1]:
            if filter.startswith("photo"):
                return self.api.user_media_photos(self.user)
            elif filter.startswith("video"):
                return self.api.user_media_videos(self.user)
            else:
                raise self.exc.AbortExtraction(
                    f"Invalid media filter '{filter}'")
        return self.api.user_media(self.user)


class TwitterLikesExtractor(TwitterExtractor):
    """Extractor for liked tweets"""
    subcategory = "likes"
    pattern = BASE_PATTERN + r"/(i/history|[^/?#]+)/likes(?!\w)"
    example = "https://x.com/i/history/likes"

    def tweets(self):
        if self.user == "i/history":
            if twid := self.cookies.get("twid", domain=self.cookies_domain):
                self.user = "id:" + twid.rpartition("%3D")[2]
            else:
                raise self.exc.AuthRequired("'twid' cookie")
        self.replies = True if self.replies else False
        return self.api.user_likes(self.user)


class TwitterBookmarkExtractor(TwitterExtractor):
    """Extractor for bookmarked tweets"""
    subcategory = "bookmark"
    pattern = (BASE_PATTERN +
               r"/i/(?:history(?:/bookmarks(?:/(\d+))?)?|bookmarks)/?$")
    example = "https://x.com/i/history"

    def tweets(self):
        self.replies = True if self.replies else False
        if self.user:
            self.kwdict["bookmark_folder"] = self.user
            return self.api.bookmark_folder_timeline(self.user)
        return self.api.bookmarks()

    def _transform_tweet(self, tweet):
        tdata = TwitterExtractor._transform_tweet(self, tweet)
        tdata["date_bookmarked"] = dt.parse_ts(
            (int(tweet["sortIndex"] or 0) >> 20) / 1000)
        return tdata


class TwitterListExtractor(TwitterExtractor):
    """Extractor for Twitter lists"""
    subcategory = "list"
    pattern = BASE_PATTERN + r"/i/lists/(\d+)/?$"
    example = "https://x.com/i/lists/12345"

    def tweets(self):
        return self.api.list_latest_tweets_timeline(self.user)


class TwitterListMembersExtractor(TwitterExtractor):
    """Extractor for members of a Twitter list"""
    subcategory = "list-members"
    pattern = BASE_PATTERN + r"/i/lists/(\d+)/members"
    example = "https://x.com/i/lists/12345/members"

    def items(self):
        self.login()
        return self._users_result(self.api.list_members(self.user))


class TwitterFollowingExtractor(TwitterExtractor):
    """Extractor for followed users"""
    subcategory = "following"
    pattern = USER_PATTERN + r"/following(?!\w)"
    example = "https://x.com/USER/following"

    def items(self):
        self.login()
        return self._users_result(self.api.user_following(self.user))


class TwitterFollowersExtractor(TwitterExtractor):
    """Extractor for a user's followers"""
    subcategory = "followers"
    pattern = USER_PATTERN + r"/(verified_)?followers(_you_follow)?(?!\w)"
    example = "https://x.com/USER/followers"

    def items(self):
        self.login()
        user, verified, known = self.groups
        if verified is not None:
            followers = self.api.user_followers_verified(user)
        elif known is not None:
            followers = self.api.user_followers_known(user)
        else:
            followers = self.api.user_followers(user)
        return self._users_result(followers)


class TwitterCommunityExtractor(TwitterExtractor):
    """Extractor for a Twitter community"""
    subcategory = "community"
    directory_fmt = ("{category}", "Communities",
                     "{community[name]} ({community[id]})")
    archive_fmt = "C_{community[id]}_{tweet_id}_{num}"
    pattern = BASE_PATTERN + r"/i/communities/(\d+)"
    example = "https://x.com/i/communities/12345"

    def tweets(self):
        if self.textonly:
            return self.api.community_tweets_timeline(self.user)
        return self.api.community_media_timeline(self.user)


class TwitterCommunitiesExtractor(TwitterExtractor):
    """Extractor for followed Twitter communities"""
    subcategory = "communities"
    directory_fmt = TwitterCommunityExtractor.directory_fmt
    archive_fmt = TwitterCommunityExtractor.archive_fmt
    pattern = BASE_PATTERN + r"/([^/?#]+)/communities/?$"
    example = "https://x.com/i/communities"

    def tweets(self):
        return self.api.communities_main_page_timeline(self.user)


class TwitterEventExtractor(TwitterExtractor):
    """Extractor for Tweets from a Twitter Event"""
    subcategory = "event"
    directory_fmt = ("{category}", "Events",
                     "{event[id]} {event[short_title]}")
    pattern = BASE_PATTERN + r"/i/events/(\d+)"
    example = "https://x.com/i/events/12345"

    def tweets(self):
        self.kwdict["event"] = self.api.live_event(self.user)
        return self.api.live_event_timeline(self.user)


class TwitterTweetExtractor(TwitterExtractor):
    """Extractor for individual tweets"""
    subcategory = "tweet"
    pattern = (BASE_PATTERN + r"/([^/?#]+|i/web)/status/(\d+)"
               r"/?(?:$|\?|#|photo/|video/)")
    example = "https://x.com/USER/status/12345"

    def __init__(self, match):
        TwitterExtractor.__init__(self, match)
        self.tweet_id = match[2]

    def tweets(self):
        if conversations := self.config("conversations"):
            self._accessible = (conversations == "accessible")
            return self._tweets_conversation(self.tweet_id)

        endpoint = self.config("tweet-endpoint")
        if endpoint == "detail" or endpoint in {None, "auto"} and \
                self.api.headers["x-twitter-auth-type"]:
            return self._tweets_detail(self.tweet_id)

        return self._tweets_single(self.tweet_id)

    def _tweets_single(self, tweet_id):
        tweet = self.api.tweet_result_by_rest_id(tweet_id)

        try:
            self._assign_user(tweet["core"]["user_results"]["result"])
        except KeyError as exc:
            self.log.traceback(exc)
            raise self.exc.AbortExtraction(
                f"'{tweet.get('reason') or 'Unavailable'}'")

        if legacy := tweet.pop("legacy", None):
            tweet.update(legacy)
        tweet["id_str"] = tweet["rest_id"]
        tweet["extended_entities"] = {
            "media": tweet.pop("media_entities2", "")}
        yield tweet

        if not self.quoted:
            return

        while True:
            parent_id = tweet["rest_id"]
            quoted = tweet.get("quoted_tweet_results")
            if not quoted:
                break

            tweet = quoted.get("result")
            tweet_id = quoted.get("rest_id")
            if tweet and len(tweet) < 8 and tweet_id:
                tweet = self.api.tweet_result_by_rest_id(tweet_id)
            if legacy := tweet.pop("legacy", None):
                tweet.update(legacy)
            else:
                self.log.debug("%s: %s", tweet_id, tweet)
                break

            tweet["id_str"] = tweet["rest_id"]
            tweet["extended_entities"] = {
                "media": tweet.pop("media_entities2", "")}
            tweet["quoted_by_id_str"] = parent_id
            yield tweet

    def _tweets_detail(self, tweet_id):
        tweets = []

        for tweet in self.api.tweet_detail(tweet_id):
            if tweet["rest_id"] == tweet_id or \
                    tweet.get("_retweet_id_str") == tweet_id:
                if self._user_obj is None:
                    self._assign_user(tweet["core"]["user_results"]["result"])
                tweets.append(tweet)

                tweet_id = tweet["legacy"].get("quoted_status_id_str")
                if not tweet_id:
                    break

        return tweets

    def _tweets_conversation(self, tweet_id):
        tweets = self.api.tweet_detail(tweet_id)
        buffer = []

        for tweet in tweets:
            buffer.append(tweet)
            if tweet["rest_id"] == tweet_id or \
                    tweet.get("_retweet_id_str") == tweet_id:
                self._assign_user(tweet["core"]["user_results"]["result"])
                break
        else:
            # initial Tweet not accessible
            if self._accessible:
                return ()
            return buffer

        return itertools.chain(buffer, tweets)


class TwitterQuotesExtractor(TwitterExtractor):
    """Extractor for quotes of a Tweet"""
    subcategory = "quotes"
    pattern = BASE_PATTERN + r"/(?:[^/?#]+|i/web)/status/(\d+)/quotes"
    example = "https://x.com/USER/status/12345/quotes"

    def items(self):
        url = f"{self.root}/search?q=quoted_tweet_id:{self.user}"
        data = {"_extractor": TwitterSearchExtractor}
        yield Message.Queue, url, data


class TwitterInfoExtractor(TwitterExtractor):
    """Extractor for a user's profile data"""
    subcategory = "info"
    directory_fmt = ("{category}", "{name}")
    pattern = USER_PATTERN + r"/info"
    example = "https://x.com/USER/info"

    def items(self):
        screen_name = self.user
        if screen_name.startswith("id:"):
            user = self.cache(self.api.user_by_rest_id, screen_name[3:])
        else:
            user = self.cache(self.api.user_by_screen_name, screen_name)

        return iter(((Message.Directory, "",
                      self._transform_user(user).copy()),))


class TwitterAvatarExtractor(TwitterExtractor):
    subcategory = "avatar"
    filename_fmt = "avatar {date}.{extension}"
    archive_fmt = "AV_{user[id]}_{date}"
    pattern = USER_PATTERN + r"/photo"
    example = "https://x.com/USER/photo"

    def tweets(self):
        self.api._user_id(self.user)
        user = self._user_obj
        url = user["avatar"]["image_url"]

        if url == ("https://abs.twimg.com/sticky"
                   "/default_profile_images/default_profile_normal.png"):
            return ()

        url = url.replace("_normal.", ".")
        id_str = url.rsplit("/", 2)[1]

        return (self._make_tweet(user, url, id_str),)


class TwitterBackgroundExtractor(TwitterExtractor):
    subcategory = "background"
    filename_fmt = "background {date}.{extension}"
    archive_fmt = "BG_{user[id]}_{date}"
    pattern = USER_PATTERN + r"/header_photo"
    example = "https://x.com/USER/header_photo"

    def tweets(self):
        self.api._user_id(self.user)
        user = self._user_obj

        try:
            if url := user["banner"]["image_url"]:
                timestamp = url[url.rfind("/")+1:]
                id_str = str((int(timestamp) * 1000 - 1288834974657) << 22)
                return (self._make_tweet(user, url, id_str),)
        except (KeyError, ValueError) as exc:
            self.log.traceback(exc)
        return ()


class TwitterImageExtractor(Extractor):
    category = "twitter"
    subcategory = "image"
    pattern = r"https?://pbs\.twimg\.com/media/([\w-]+)(?:\?format=|\.)(\w+)"
    example = "https://pbs.twimg.com/media/ABCDE?format=jpg&name=orig"

    def __init__(self, match):
        Extractor.__init__(self, match)
        self.id, self.fmt = match.groups()
        TwitterExtractor._init_sizes(self)

    def items(self):
        base = f"https://pbs.twimg.com/media/{self.id}?format={self.fmt}&name="

        data = {
            "filename": self.id,
            "extension": self.fmt,
            "_fallback": TwitterExtractor._image_fallback(self, base),
        }

        yield Message.Directory, "", data
        yield Message.Url, base + self._size_image, data


class TwitterAPI():
    client_transaction = None

    def __init__(self, extractor):
        self.extractor = extractor
        self.log = extractor.log
        self.exc = extractor.exc

        self.root = "https://x.com/i/api"
        self._nsfw_warning = True
        self._json_dumps = util.json_dumps

        cookies = extractor.cookies
        cookies_domain = extractor.cookies_domain

        csrf = extractor.config("csrf")
        if csrf is None or csrf == "cookies":
            csrf_token = cookies.get("ct0", domain=cookies_domain)
        else:
            csrf_token = None
        if not csrf_token:
            csrf_token = util.generate_token()
            cookies.set("ct0", csrf_token, domain=cookies_domain)

        auth_token = cookies.get("auth_token", domain=cookies_domain)

        self.headers = {
            "Accept": "*/*",
            "Referer": extractor.root + "/",
            "content-type": "application/json",
            "x-guest-token": None,
            "x-twitter-auth-type": "OAuth2Session" if auth_token else None,
            "x-csrf-token": csrf_token,
            "x-twitter-client-language": "en",
            "x-twitter-active-user": "yes",
            "x-client-transaction-id": None,
            "Sec-Fetch-Dest": "empty",
            "Sec-Fetch-Mode": "cors",
            "Sec-Fetch-Site": "same-origin",
            "authorization": "Bearer AAAAAAAAAAAAAAAAAAAAANRILgAAAAAAnNwIzUejR"
                             "COuH5E6I8xnZz4puTs%3D1Zv7ttfk8LF81IUq16cHjhLTvJu"
                             "4FA33AGWWjCpTnA",
        }
        self.params = {
            "include_profile_interstitial_type": "1",
            "include_blocking": "1",
            "include_blocked_by": "1",
            "include_followed_by": "1",
            "include_want_retweets": "1",
            "include_mute_edge": "1",
            "include_can_dm": "1",
            "include_can_media_tag": "1",
            "include_ext_is_blue_verified": "1",
            "include_ext_verified_type": "1",
            "include_ext_profile_image_shape": "1",
            "skip_status": "1",
            "cards_platform": "Web-12",
            "include_cards": "1",
            "include_ext_alt_text": "true",
            "include_ext_limited_action_results": "true",
            "include_quote_count": "true",
            "include_reply_count": "1",
            "tweet_mode": "extended",
            "include_ext_views": "true",
            "include_entities": "true",
            "include_user_entities": "true",
            "include_ext_media_color": "true",
            "include_ext_media_availability": "true",
            "include_ext_sensitive_media_warning": "true",
            "include_ext_trusted_friends_metadata": "true",
            "send_error_codes": "true",
            "simple_quoted_tweet": "true",
            "cursor": None,
            "count": "20",
            "ext": "mediaStats,highlightedLabel,parodyCommentaryFanLabel,"
                   "voiceInfo,birdwatchPivot,superFollowMetadata,"
                   "unmentionInfo,editControl,article",
        }

        self.features = {
            "hidden_profile_subscriptions_enabled": True,
            "profile_label_improvements_pcf_label_in_post_enabled": True,
            "responsive_web_profile_redirect_enabled": True,
            "rweb_tipjar_consumption_enabled": False,
            "verified_phone_label_enabled": False,
            "highlights_tweets_tab_ui_enabled": True,
            "responsive_web_twitter_article_notes_tab_enabled": True,
            "subscriptions_feature_can_gift_premium": False,
            "creator_subscriptions_tweet_preview_api_enabled": True,
            "responsive_web_graphql_timeline_navigation_enabled": True,
        }
        self.features_pagination = {
            "rweb_video_screen_enabled": False,
            "rweb_cashtags_enabled": True,
            "profile_label_improvements_pcf_label_in_post_enabled": True,
            "responsive_web_profile_redirect_enabled": True,
            "rweb_tipjar_consumption_enabled": False,
            "verified_phone_label_enabled": False,
            "creator_subscriptions_tweet_preview_api_enabled": True,
            "responsive_web_graphql_timeline_navigation_enabled": True,
            "premium_content_api_read_enabled": False,
            "communities_web_enable_tweet_community_results_fetch": True,
            "c9s_tweet_anatomy_moderator_badge_enabled": True,
            "responsive_web_grok_analyze_button_fetch_trends_enabled": False,
            "responsive_web_grok_analyze_post_followups_enabled": True,
            "rweb_cashtags_composer_attachment_enabled": True,
            "responsive_web_jetfuel_frame": True,
            "rweb_sports_post_context_enabled": True,
            "x_elections_post_context_enabled": True,
            "responsive_web_grok_share_attachment_enabled": True,
            "responsive_web_grok_annotations_enabled": True,
            "articles_preview_enabled": True,
            "responsive_web_edit_tweet_api_enabled": True,
            "rweb_conversational_replies_downvote_enabled": False,
            "graphql_is_translatable_rweb_tweet_is_translatable_enabled": True,
            "view_counts_everywhere_api_enabled": True,
            "longform_notetweets_consumption_enabled": True,
            "responsive_web_twitter_article_tweet_consumption_enabled": True,
            "content_disclosure_indicator_enabled": True,
            "content_disclosure_ai_generated_indicator_enabled": True,
            "responsive_web_grok_show_grok_translated_post": True,
            "responsive_web_grok_analysis_button_from_backend": True,
            "post_ctas_fetch_enabled": False,
            "freedom_of_speech_not_reach_fetch_enabled": True,
            "standardized_nudges_misinfo": True,
            "tweet_with_visibility_results_"
            "prefer_gql_limited_actions_policy_enabled": True,
            "longform_notetweets_rich_text_read_enabled": True,
            "longform_notetweets_inline_media_enabled": False,
            "responsive_web_nested_quote_preview_enabled": True,
            "responsive_web_grok_image_annotation_enabled": True,
            "responsive_web_grok_imagine_annotation_enabled": True,
            "responsive_web_made_on_x_label_enabled": False,
            "responsive_web_grok_community_note_"
            "auto_translation_is_enabled": True,
            "responsive_web_enhance_cards_enabled": False,
        }
        self.field_toggles = {
            "withPayments": False,
            "withArticlePlainText": False,
        }

    def tweet_result_by_rest_id(self, tweet_id):
        endpoint = "/graphql/Ie01-ypGXi_wKj5mymj_Gw/TweetResultByRestId"
        variables = {
            "restId": tweet_id,
            "withFocalTweet": True,
            "__relay_internal__pv__xclients"
            "featuresappviewerisloggedinrelayprovider": False,
            "__relay_internal__pv__xclients"
            "featurestweetcomponentsgrokanalyzepostrelayprovider": True,
            "__relay_internal__pv__xclients"
            "featurestranslationnoteautotranslationenabledrelayprovider": True,
            "__relay_internal__pv__xclients"
            "featurestranslationgroktranslatedpostenabledrelayprovider": True,
            "__relay_internal__pv__"
            "liveeventpostcontextenabledrelayprovider": True,
            "__relay_internal__pv__"
            "sportspostcontextenabledrelayprovider": True,
        }
        params = {"variables": self._json_dumps(variables)}
        data = self._call(endpoint, params)

        try:
            tweet = data["data"]["tweet_result_by_rest_id"]["result"]
        except KeyError:
            return data

        if "tweet" in tweet:
            tweet = tweet["tweet"]

        if tweet.get("__typename") == "TweetUnavailable":
            reason = tweet.get("reason")
            if reason in {"NsfwViewerHasNoStatedAge", "NsfwLoggedOut"}:
                raise self.exc.AuthRequired(message="NSFW Tweet")
            if reason == "Protected":
                raise self.exc.AuthRequired(message="Protected Tweet")
            raise self.exc.AbortExtraction(f"Tweet unavailable ('{reason}')")

        return tweet

    def tweet_detail(self, tweet_id, cursor=None):
        endpoint = "/graphql/qpemjmVMoTWDvcRT43JIVQ/TweetDetail"
        variables = {
            "focalTweetId": tweet_id,
            "referrer": "profile",
            #  "controller_data": "...",
            "with_rux_injections": False,
            #  "rankingMode": "Relevance",
            "includePromotedContent": False,
            "withCommunity": True,
            "withQuickPromoteEligibilityTweetFields": False,
            "withBirdwatchNotes": True,
            "withVoice": True,
        }
        field_toggles = {
            "withPayments": False,
            "withDmBlocks": False,
            "withArticleRichContentState": True,
            "withArticlePlainText": False,
            "withArticleSummaryText": True,
            "withArticleVoiceOver": True,
            "withGrokAnalyze": False,
            "withDisallowedReplyControls": False,
        }
        return self._pagination_tweets(
            endpoint, variables,
            ("threaded_conversation_with_injections_v2",),
            field_toggles=field_toggles, cursor=cursor)

    def user_original_timeline(self, handle):
        endpoint = "/graphql/ZFKu1DFS63hgrkLzR3Hsdw/UserOriginalsTimeline"
        variables = {
            "userId": self._user_id(handle),
            "count": self.extractor.config("limit", 50),
            "includePromotedContent": False,
            "withQuickPromoteEligibilityTweetFields": False,
            "withVoice": True,
        }
        return self._pagination_tweets(endpoint, variables)

    def user_tweets_and_replies(self, handle):
        endpoint = "/graphql/FmuxExUC21Xn_C2NwtX5sQ/UserTweetsAndReplies"
        variables = {
            "userId": self._user_id(handle),
            "count": self.extractor.config("limit", 50),
            "includePromotedContent": False,
            "withCommunity": True,
            "withQuickPromoteEligibilityTweetFields": False,
            "withVoice": True,
        }
        return self._pagination_tweets(endpoint, variables)

    def user_replies(self, handle):
        endpoint = "/graphql/e2U1WlALwVhjkDBJnkcLnA/UserRepliesTimeline"
        variables = {
            "userId": self._user_id(handle),
            "count": self.extractor.config("limit", 50),
            "includePromotedContent": False,
            "withQuickPromoteEligibilityTweetFields": False,
            "withVoice": True,
        }
        return self._pagination_tweets(endpoint, variables)

    def user_reposts(self, handle):
        endpoint = "/graphql/q5tCz6UCo5FOK8DSqsjS2A/UserRepostsTimeline"
        variables = {
            "userId": self._user_id(handle),
            "count": self.extractor.config("limit", 50),
            "includePromotedContent": False,
            "withVoice": True,
        }
        return self._pagination_tweets(endpoint, variables)

    def user_highlights(self, handle):
        endpoint = "/graphql/clDqp0dS11B6eNOEF6oYhQ/UserHighlightsTweets"
        variables = {
            "userId": self._user_id(handle),
            "count": self.extractor.config("limit", 50),
            "includePromotedContent": False,
            "withVoice": True,
        }
        return self._pagination_tweets(endpoint, variables)

    def user_articles(self, handle):
        endpoint = "/graphql/9Yf6bKYpvNL8ungvkqMlTw/UserArticlesTweets"
        variables = {
            "userId": self._user_id(handle),
            "count": self.extractor.config("limit", 50),
            "includePromotedContent": False,
            "withVoice": True,
        }
        return self._pagination_tweets(endpoint, variables)

    def user_media(self, handle):
        endpoint = "/graphql/jCRhbOzdgOHp6u9H4g2tEg/UserMedia"
        variables = {
            "userId": self._user_id(handle),
            "count": self.extractor.config("limit", 50),
            "includePromotedContent": False,
            "withClientEventToken": False,
            "withBirdwatchNotes": False,
            "withVoice": True,
        }
        return self._pagination_tweets(endpoint, variables)

    def user_media_photos(self, handle):
        endpoint = "/graphql/9SiNhJMRCvjdE957jGo3aQ/UserPhotoTimeline"
        variables = {
            "userId": self._user_id(handle),
            "count": self.extractor.config("limit", 50),
            "includePromotedContent": False,
            "withClientEventToken": False,
            "withBirdwatchNotes": False,
            "withVoice": True,
        }
        return self._pagination_tweets(endpoint, variables)

    def user_media_videos(self, handle):
        endpoint = "/graphql/pPxk1XFyAcJJ28hNFCLjTA/UserVideoTimeline"
        variables = {
            "userId": self._user_id(handle),
            "count": self.extractor.config("limit", 50),
            "includePromotedContent": False,
            "withClientEventToken": False,
            "withBirdwatchNotes": False,
            "withVoice": True,
        }
        return self._pagination_tweets(endpoint, variables)

    def user_likes(self, handle):
        endpoint = "/graphql/a6ZbplAY_XzbVt5jy_Ko_Q/Likes"
        variables = {
            "userId": self._user_id(handle),
            "count": self.extractor.config("limit", 50),
            "includePromotedContent": False,
            "withClientEventToken": False,
            "withBirdwatchNotes": False,
            "withVoice": True,
        }
        return self._pagination_tweets(endpoint, variables)

    def bookmarks(self):
        endpoint = "/graphql/jbqsfdzI0EMFHAtpEC6vyA/Bookmarks"
        variables = {
            "count": self.extractor.config("limit", 50),
            "includePromotedContent": False,
        }
        return self._pagination_tweets(
            endpoint, variables, ("bookmark_timeline_v2", "timeline"),
            stop_tweets=128)

    def bookmark_folder_timeline(self, folder_id):
        endpoint = "/graphql/nz7Djl5BU-GrZck9H4HnUA/BookmarkFolderTimeline"
        variables = {
            "bookmark_collection_id": folder_id,
            "count": self.extractor.config("limit", 50),
            "includePromotedContent": False,
        }
        return self._pagination_tweets(
            endpoint, variables, ("bookmark_collection_timeline", "timeline"))

    def search_timeline(self, query, product=None):
        cfg = self.extractor.config

        if product is not None or (product := cfg("search-results")):
            product = {
                "top"  : "Top",
                "live" : "Latest",
                "user" : "People",
                "media": "Media",
                "list" : "Lists",
            }.get(product.lower(), product).capitalize()
        else:
            product = "Latest"

        endpoint = "/graphql/3fEctOs2-FvTB7_mvm1hrQ/SearchTimeline"
        variables = {
            "rawQuery": query,
            "count": cfg("search-limit", 20),
            "querySource": "typed_query",
            "product": product,
            "withGrokTranslatedBio": False,
            "withQuickPromoteEligibilityTweetFields": False,
        }

        pgn = cfg("search-pagination")
        if pgn in {"max_id", "maxid", "id"}:
            update_variables = self._update_variables_search_maxid
            self._var_maxid_prev = None
        elif pgn in {"until", "date", "datetime", "dt"}:
            update_variables = self._update_variables_search_date
            self._var_date_prev = None
        else:
            update_variables = None

        stop_tweets = cfg("search-stop")
        if stop_tweets is None or stop_tweets == "auto":
            stop_tweets = 3

        return self._pagination_tweets(
            endpoint, variables,
            ("search_by_raw_query", "search_timeline", "timeline"),
            stop_tweets=stop_tweets, update_variables=update_variables)

    def community_tweets_timeline(self, community_id):
        endpoint = "/graphql/jegGVG9ZRxfsKgRH8TGCKw/CommunityTweetsTimeline"
        variables = {
            "communityId": community_id,
            "count": self.extractor.config("limit", 50),
            "displayLocation": "Community",
            "rankingMode": "Recency",
            "withCommunity": True,
        }
        return self._pagination_tweets(
            endpoint, variables,
            ("communityResults", "result", "ranked_community_timeline",
             "timeline"))

    def community_media_timeline(self, community_id):
        endpoint = "/graphql/J40ERczeKx9pcsGDOy4RUw/CommunityMediaTimeline"
        variables = {
            "communityId": community_id,
            "count": self.extractor.config("limit", 50),
            "withCommunity": True,
        }
        return self._pagination_tweets(
            endpoint, variables,
            ("communityResults", "result", "community_media_timeline",
             "timeline"))

    def communities_main_page_timeline(self, screen_name):
        endpoint = ("/graphql/5h54Ox8jmJ7Y2vu8xVkCww"
                    "/CommunitiesMainPageTimeline")
        variables = {
            "count": self.extractor.config("limit", 50),
            "withCommunity": True,
        }
        return self._pagination_tweets(
            endpoint, variables,
            ("viewer", "communities_timeline", "timeline"))

    def home_timeline(self):
        endpoint = "/graphql/fedFLLzmiCAuzPgA8lyh8Q/HomeTimeline"
        variables = {
            "count": self.extractor.config("limit", 50),
            "includePromotedContent": False,
            "withCommunity": True,
            "seenTweetIds": [],
        }
        field_toggles = {
            "withPayments": False,
        }
        return self._pagination_tweets(
            endpoint, variables, ("home", "home_timeline_urt"),
            field_toggles=field_toggles)

    def home_latest_timeline(self):
        endpoint = "/graphql/GjleyyGw4xvWe5tn8EQt9w/HomeLatestTimeline"
        variables = {
            "count": self.extractor.config("limit", 50),
            "enableRanking": False,
            "includePromotedContent": False,
        }
        field_toggles = {
            "withPayments": False,
        }
        return self._pagination_tweets(
            endpoint, variables, ("home", "home_timeline_urt"),
            field_toggles=field_toggles)

    def live_event_timeline(self, event_id):
        endpoint = f"/2/live_event/timeline/{event_id}.json"
        params = self.params.copy()
        params["timeline_id"] = "recap"
        params["urt"] = "true"
        params["get_annotations"] = "true"
        return self._pagination_rest(endpoint, params)

    def live_event(self, event_id):
        endpoint = f"/1.1/live_event/1/{event_id}/timeline.json"
        params = self.params.copy()
        params["count"] = "0"
        params["urt"] = "true"
        return (self._call(endpoint, params)
                ["twitter_objects"]["live_events"][event_id])

    def list_latest_tweets_timeline(self, list_id):
        endpoint = "/graphql/UMc_lPEeKz_WiKSY8ZT7yw/ListLatestTweetsTimeline"
        variables = {
            "listId": list_id,
            "count": self.extractor.config("limit", 50),
        }
        return self._pagination_tweets(
            endpoint, variables, ("list", "tweets_timeline", "timeline"))

    def list_members(self, list_id):
        endpoint = "/graphql/vgA6FHTOKJQ1rJ7iiHc0xw/ListMembers"
        variables = {
            "listId": list_id,
            "count": self.extractor.config("limit", 50),
        }
        return self._pagination_users(
            endpoint, variables, ("list", "members_timeline", "timeline"))

    def friends_following_list(self, user_id):
        endpoint = "/1.1/friends/following/list.json"
        params = {
            "include_profile_interstitial_type": "1",
            "include_blocking": "1",
            "include_blocked_by": "1",
            "include_followed_by": "1",
            "include_want_retweets": "1",
            "include_mute_edge": "1",
            "include_can_dm": "1",
            "include_can_media_tag": "1",
            "include_ext_is_blue_verified": "1",
            "include_ext_verified_type": "1",
            "include_ext_profile_image_shape": "1",
            "skip_status": "1",
            "cursor": "-1",
            "user_id": user_id,
            "count": "3",
            "with_total_count": "true",
        }
        return self._call(endpoint, params)

    def notifications_devicefollow(self):
        endpoint = "/2/notifications/device_follow.json"
        params = self.params.copy()
        params["count"] = self.extractor.config("limit", 50)
        return self._pagination_rest(endpoint, params)

    def user_followers(self, handle):
        endpoint = "/graphql/QgDRdL1wGs4vS0mZ0qKHkA/Followers"
        variables = {
            "userId": self._user_id(handle),
            "count": self.extractor.config("limit", 50),
            "includePromotedContent": False,
            "withGrokTranslatedBio": True,
        }
        return self._pagination_users(endpoint, variables)

    def user_followers_verified(self, handle):
        endpoint = "/graphql/yeHz6Pbno-kijajOobPLNg/BlueVerifiedFollowers"
        variables = {
            "userId": self._user_id(handle),
            "count": self.extractor.config("limit", 50),
            "includePromotedContent": False,
            "withGrokTranslatedBio": True,
        }
        return self._pagination_users(endpoint, variables)

    def user_followers_known(self, handle):
        endpoint = "/graphql/84Pvhd0CoG9mTIHy5DxrdA/FollowersYouKnow"
        variables = {
            "userId": self._user_id(handle),
            "count": self.extractor.config("limit", 50),
            "includePromotedContent": False,
            "withGrokTranslatedBio": True,
        }
        return self._pagination_users(endpoint, variables)

    def user_following(self, handle):
        endpoint = "/graphql/QPaR5ONQTW_KyiEXQCHP4g/Following"
        variables = {
            "userId": self._user_id(handle),
            "count": self.extractor.config("limit", 50),
            "includePromotedContent": False,
            "withGrokTranslatedBio": True,
        }
        return self._pagination_users(endpoint, variables)

    def user_by_rest_id(self, rest_id):
        endpoint = "/graphql/mxaYWwt52eAb6OAzYHMVzg/UserByRestId"
        features = self.features
        params = {
            "variables": self._json_dumps({
                "userId": rest_id,
            }),
            "features": self._json_dumps(features),
        }
        return self._call(endpoint, params)["data"]["user"]["result"]

    def user_by_screen_name(self, screen_name):
        endpoint = "/graphql/AMIBMjtxEEATh4z8V9GtRg/UserByScreenName"
        features = self.features.copy()
        features["subscriptions_verification_info_"
                 "is_identity_verified_enabled"] = True
        features["subscriptions_verification_info_"
                 "verified_since_enabled"] = True
        params = {
            "variables": self._json_dumps({
                "screen_name": screen_name,
                "withGrokTranslatedBio": False,
            }),
            "features": self._json_dumps(features),
            "fieldToggles": self._json_dumps({
                "withPayments": False,
                "withAuxiliaryUserLabels": True,
            }),
        }
        return self._call(endpoint, params)["data"]["user"]["result"]

    def user_about_account(self, screen_name):
        endpoint = "/graphql/TzOG2twZEfhr9KmClvVVqA/AboutAccountQuery"
        params = {"variables": self._json_dumps({"screenName": screen_name})}
        return (self._call(endpoint, params)
                ["data"]["user_result_by_screen_name"]["result"])

    def _user_id(self, handle):
        user = ()
        extr = self.extractor
        try:
            if handle.startswith("id:"):
                user = extr.cache(self.user_by_rest_id, handle[3:])
            else:
                user = extr.cache(self.user_by_screen_name, handle)
            extr._assign_user(user)
            return user["rest_id"]
        except KeyError:
            if user and user.get("__typename") == "UserUnavailable":
                raise extr.exc.NotFoundError(user["message"], False)
            else:
                raise extr.exc.NotFoundError("user")

    def _guest_token(self):
        endpoint = "/1.1/guest/activate.json"
        self.log.info("Requesting guest token")
        return str(self._call(
            endpoint, None, "POST", False, "https://api.x.com",
        )["guest_token"])

    def _authenticate_guest(self):
        guest_token = self.extractor.cache(
            self._guest_token, _key=None, _exp=3600, _mem=False)
        if guest_token != self.headers["x-guest-token"]:
            self.headers["x-guest-token"] = guest_token
            self.extractor.cookies.set(
                "gt", guest_token, domain=self.extractor.cookies_domain)

    def _client_transaction(self):
        self.log.info("Initializing client transaction keys")

        ct = self.extractor.utils("transaction_id").ClientTransaction()
        ct.initialize(self.extractor)

        # update 'x-csrf-token' header (#7467)
        csrf_token = self.extractor.cookies.get(
            "ct0", domain=self.extractor.cookies_domain)
        if csrf_token:
            self.headers["x-csrf-token"] = csrf_token

        return ct

    def _transaction_id(self, url, method="GET"):
        if self.client_transaction is None:
            TwitterAPI.client_transaction = self.extractor.cache(
                self._client_transaction, _key=None, _exp=10_800, _mem=False)
        path = url[url.find("/", 8):]
        self.headers["x-client-transaction-id"] = \
            self.client_transaction.generate_transaction_id(method, path)

    def _call(self, endpoint, params, method="GET", auth=True, root=None):
        url = (self.root if root is None else root) + endpoint

        while True:
            if auth:
                if self.headers["x-twitter-auth-type"]:
                    self._transaction_id(url, method)
                else:
                    self._authenticate_guest()

            response = self.extractor.request(
                url, method=method, params=params,
                headers=self.headers, fatal=None)

            # update 'x-csrf-token' header (#1170)
            if csrf_token := response.cookies.get("ct0"):
                self.headers["x-csrf-token"] = csrf_token

            remaining = int(response.headers.get("x-rate-limit-remaining", 6))
            if remaining < 6 and remaining <= random.randrange(1, 6):
                self._handle_ratelimit(response)
                continue

            try:
                data = response.json()
            except ValueError:
                data = {"errors": ({"message": response.text},)}

            errors = data.get("errors")
            if not errors:
                return data

            retry = False
            for error in errors:
                if msg := error.get("message") or "":
                    self.log.warning("'%s'", msg)
                self.log.debug("API error: %s", error)

                if "this account is temporarily locked" in msg:
                    msg = "Account temporarily locked"
                    if self.extractor.config("locked") != "wait":
                        raise self.exc.AuthorizationError(msg)
                    self.log.warning(msg)
                    self.extractor.input("Press ENTER to retry.")
                    retry = True

                elif "ould not authenticate you" in msg:
                    raise self.exc.AbortExtraction(f"'{msg}'")

                elif msg.lower().startswith("timeout"):
                    retry = True

            if retry:
                if self.headers["x-twitter-auth-type"]:
                    self.log.debug("Retrying API request")
                    continue
                else:
                    # fall through to "Login Required"
                    response.status_code = 404

            if response.status_code < 400:
                return data
            elif response.status_code in {403, 404} and \
                    not self.headers["x-twitter-auth-type"]:
                raise self.exc.AuthRequired(
                    "authenticated cookies", "timeline")
            elif response.status_code == 429:
                self._handle_ratelimit(response)
                continue

            # error
            try:
                errors = ", ".join(e["message"] for e in errors)
            except Exception:
                pass

            raise self.exc.AbortExtraction(
                f"{response.status_code} {response.reason} ({errors})")

    def _pagination_rest(self, endpoint, params):
        extr = self.extractor
        if cursor := extr._init_cursor():
            params["cursor"] = cursor
        original_retweets = (extr.retweets == "original")
        bottom = ("cursor-bottom-", "sq-cursor-bottom")

        while True:
            data = self._call(endpoint, params)

            instructions = data["timeline"]["instructions"]
            if not instructions:
                return extr._update_cursor(None)

            tweets = data["globalObjects"]["tweets"]
            users = data["globalObjects"]["users"]
            tweet_id = cursor = None
            tweet_ids = []
            entries = ()

            # process instructions
            for instr in instructions:
                if "addEntries" in instr:
                    entries = instr["addEntries"]["entries"]
                elif "replaceEntry" in instr:
                    entry = instr["replaceEntry"]["entry"]
                    if entry["entryId"].startswith(bottom):
                        cursor = (entry["content"]["operation"]
                                  ["cursor"]["value"])

            # collect tweet IDs and cursor value
            for entry in entries:
                entry_startswith = entry["entryId"].startswith

                if entry_startswith(("tweet-", "sq-I-t-")):
                    tweet_ids.append(
                        entry["content"]["item"]["content"]["tweet"]["id"])

                elif entry_startswith("homeConversation-"):
                    tweet_ids.extend(
                        entry["content"]["timelineModule"]["metadata"]
                        ["conversationMetadata"]["allTweetIds"][::-1])

                elif entry_startswith(bottom):
                    cursor = entry["content"]["operation"]["cursor"]
                    if not cursor.get("stopOnEmptyResponse", True):
                        # keep going even if there are no tweets
                        tweet_id = True
                    cursor = cursor["value"]

                elif entry_startswith("conversationThread-"):
                    tweet_ids.extend(
                        item["entryId"][6:]
                        for item in entry["content"]["timelineModule"]["items"]
                        if item["entryId"].startswith("tweet-")
                    )

            # process tweets
            for tweet_id in tweet_ids:
                try:
                    tweet = tweets[tweet_id]
                except KeyError:
                    self.log.debug("Skipping %s (deleted)", tweet_id)
                    continue

                if "retweeted_status_id_str" in tweet:
                    retweet = tweets.get(tweet["retweeted_status_id_str"])
                    if original_retweets:
                        if not retweet:
                            continue
                        retweet["retweeted_status_id_str"] = retweet["id_str"]
                        retweet["_retweet_id_str"] = tweet["id_str"]
                        tweet = retweet
                    elif retweet:
                        tweet["author"] = users[retweet["user_id_str"]]
                        if ee := retweet.get("extended_entities"):
                            tweet["extended_entities"] = ee
                tweet["user"] = users[tweet["user_id_str"]]
                yield tweet

                if "quoted_status_id_str" in tweet:
                    if quoted := tweets.get(tweet["quoted_status_id_str"]):
                        quoted = quoted.copy()
                        quoted["author"] = users[quoted["user_id_str"]]
                        quoted["quoted_by"] = tweet["user"]["screen_name"]
                        quoted["quoted_by_id_str"] = tweet["id_str"]
                        yield quoted

            # stop on empty response
            if not cursor or (not tweets and not tweet_id):
                return extr._update_cursor(None)
            params["cursor"] = extr._update_cursor(cursor)

    def _pagination_tweets(self, endpoint, variables,
                           path=None, stop_tweets=0, update_variables=None,
                           features=None, field_toggles=None, cursor=None):
        extr = self.extractor
        original_retweets = (extr.retweets == "original")
        pinned_tweet = True if extr.pinned else None
        stop_tweets_max = stop_tweets
        api_retries = None

        if (count := variables.get("count")) and count.__class__ is list:
            count = count.copy()
            count.reverse()
            self.log.debug("Using 'count: %s'", count[-1])
            variables["count"] = count.pop()
        else:
            count = False

        params = {"variables": None}
        if cursor is not None or (cursor := extr._init_cursor()):
            variables["cursor"] = cursor
        if features is None:
            features = self.features_pagination
        if features:
            params["features"] = self._json_dumps(features)
        if field_toggles is None and path is None:
            field_toggles = self.field_toggles
        if field_toggles:
            params["fieldToggles"] = self._json_dumps(field_toggles)

        while True:
            params["variables"] = self._json_dumps(variables)
            data = self._call(endpoint, params)

            try:
                if path is None:
                    instructions = (data["data"]["user"]["result"]["timeline"]
                                    ["timeline"]["instructions"])
                else:
                    instructions = data["data"]
                    for key in path:
                        instructions = instructions[key]
                    instructions = instructions["instructions"]

                cursor = None
                entries = None
                for instr in instructions:
                    instr_type = instr.get("type")
                    if instr_type == "TimelineAddEntries":
                        if entries:
                            entries.extend(instr["entries"])
                        else:
                            entries = instr["entries"]
                    elif instr_type == "TimelineAddToModule":
                        entries = instr["moduleItems"]
                    elif instr_type == "TimelinePinEntry":
                        if pinned_tweet is not None:
                            pinned_tweet = instr["entry"]
                    elif instr_type == "TimelineReplaceEntry":
                        entry = instr["entry"]
                        if entry["entryId"].startswith("cursor-bottom-"):
                            cursor = entry["content"]["value"]
                if entries is None:
                    if not cursor:
                        return extr._update_cursor(None)
                    entries = ()

            except LookupError:
                extr.log.debug(data)

                if errors := data.get("errors"):
                    if api_retries is None:
                        api_tries = 1
                        api_retries = extr.config("retries-api", 9)
                        if api_retries < 0:
                            api_retries = float("inf")

                    err = []
                    srv = False
                    for e in errors:
                        err.append(f"- '{e.get('message') or e.get('name')}'")
                        if e.get("source") == "Server":
                            srv = True

                    self.log.warning("API errors (%s/%s):\n%s",
                                     api_tries, api_retries+1, "\n".join(err))
                    if srv and api_tries <= api_retries:
                        api_tries += 1
                        continue

                if user := extr._user_obj:
                    core = user.get("core") or user["legacy"]
                    if (user.get("relationship_perspectives") or
                            user["legacy"]).get("blocked_by"):
                        if self.headers["x-twitter-auth-type"] and \
                                extr.config("logout"):
                            extr.cookies_file = None
                            del extr.cookies["auth_token"]
                            self.headers["x-twitter-auth-type"] = None
                            extr.log.info("Retrying API request as guest")
                            continue
                        raise self.exc.AuthorizationError(
                            core["screen_name"] + " blocked your account")
                    if (user.get("privacy") or
                            user["legacy"]).get("protected"):
                        raise self.exc.AuthorizationError(
                            core["screen_name"] + "'s Tweets are protected")

                raise self.exc.AbortExtraction(
                    "Unable to retrieve Tweets from this timeline")

            tweets = []
            tweet = last_tweet = retry = None
            api_tries = 1

            if pinned_tweet is not None and pinned_tweet.__class__ is dict:
                pinned_tweet["pinned"] = True
                tweets.append(pinned_tweet)
                pinned_tweet = None

            for entry in entries:
                esw = entry["entryId"].startswith

                if esw("tweet-"):
                    tweets.append(entry)
                elif esw(("profile-grid-",
                          "profile-photo-grid-",
                          "search-grid-",
                          "communities-grid-")):
                    if "content" in entry:
                        tweets.extend(entry["content"]["items"])
                    else:
                        tweets.append(entry)
                elif esw(("homeConversation-",
                          "profile-conversation-",
                          "conversationthread-")):
                    if "content" in entry:
                        tweets.extend(entry["content"]["items"])
                    else:
                        tweets.append(entry)
                elif esw("tombstone-"):
                    item = entry["content"]["itemContent"]
                    item["tweet_results"] = \
                        {"result": {"tombstone": item["tombstoneInfo"]}}
                    tweets.append(entry)
                elif esw("cursor-bottom-"):
                    cursor = entry["content"]
                    if "itemContent" in cursor:
                        cursor = cursor["itemContent"]
                    if not cursor.get("stopOnEmptyResponse", True):
                        # keep going even if there are no tweets
                        tweet = True
                    cursor = cursor.get("value")
                elif esw("cursor-showmorethreads-") and extr.showmore:
                    cursor = entry["content"]
                    if "displayTreatment" in cursor:
                        item = cursor["displayTreatment"].get("actionText")
                        extr.log.debug("Expanding '%s' stub",
                                       item or "Show More")
                    cursor = cursor.get("value")

            for entry in tweets:
                try:
                    item = ((entry.get("content") or entry["item"])
                            ["itemContent"])
                    if "promotedMetadata" in item and not extr.ads:
                        extr.log.debug(
                            "Skipping %s (ad)",
                            (entry.get("entryId") or "").rpartition("-")[2])
                        continue

                    tweet = item["tweet_results"]["result"]
                    if "tombstone" in tweet:
                        tweet = self._process_tombstone(
                            entry, tweet["tombstone"])
                        if not tweet:
                            continue

                    if "tweet" in tweet:
                        tweet = tweet["tweet"]
                    legacy = tweet["legacy"]
                    tweet["sortIndex"] = entry.get("sortIndex")
                except KeyError as exc:
                    tid = (entry.get("entryId") or "").rpartition("-")[2]
                    if exc.args[0] == "tweet_results" and item.get(
                            "cursorType") == "ShowMore":
                        if extr.showreplies:
                            extr.log.debug(
                                "Expanding %s ('Show replies' stub)", tid)
                            yield from self.tweet_detail(
                                variables.get("focalTweetId") or tid,
                                cursor=item["value"])
                        else:
                            extr.log.debug(
                                "Skipping %s ('Show More' stub)", tid)
                    else:
                        extr.log.debug("Skipping %s (deleted)", tid)
                    continue

                if retry is None:
                    try:
                        tweet["core"]["user_results"]["result"]
                        retry = False
                    except KeyError:
                        self.log.warning("Received Tweet results without "
                                         "'core' data ... Retrying")
                        retry = True
                        break

                if "retweeted_status_result" in legacy:
                    try:
                        retweet = legacy["retweeted_status_result"]["result"]
                        if "tweet" in retweet:
                            retweet = retweet["tweet"]
                        if original_retweets:
                            retweet["legacy"]["retweeted_status_id_str"] = \
                                retweet["rest_id"]
                            retweet["_retweet_id_str"] = tweet["rest_id"]
                            tweet = retweet
                        else:
                            legacy["retweeted_status_id_str"] = \
                                retweet["rest_id"]
                            tweet["author"] = \
                                retweet["core"]["user_results"]["result"]

                            rtlegacy = retweet["legacy"]

                            if "note_tweet" in retweet:
                                tweet["note_tweet"] = retweet["note_tweet"]

                            if ee := rtlegacy.get("extended_entities"):
                                legacy["extended_entities"] = ee

                            if "withheld_scope" in rtlegacy and \
                                    "withheld_scope" not in legacy:
                                legacy["withheld_scope"] = \
                                    rtlegacy["withheld_scope"]

                            legacy["full_text"] = rtlegacy["full_text"]
                    except Exception as exc:
                        extr.log.debug(
                            "%s:  %s: %s",
                            tweet.get("rest_id"), exc.__class__.__name__, exc)
                        continue

                yield tweet

                if "quoted_status_result" in tweet:
                    try:
                        if quoted := tweet["quoted_status_result"]:
                            quoted = quoted["result"]
                        elif extr.quoted_expand:
                            quoted_id = legacy["quoted_status_id_str"]
                            extr.log.debug("Retrieving data for quote %s",
                                           quoted_id)
                            for quoted in self.tweet_detail(quoted_id):
                                if quoted["rest_id"] == quoted_id:
                                    break
                            else:
                                quoted = {}
                        if "tweet" in quoted:
                            #  limitedActionResults
                            quoted = quoted["tweet"]
                        quoted["legacy"]["quoted_by"] = (
                            tweet["core"]["user_results"]["result"]
                            ["core"]["screen_name"])
                        quoted["legacy"]["quoted_by_id_str"] = tweet["rest_id"]
                        quoted["sortIndex"] = entry.get("sortIndex")

                        yield quoted
                    except KeyError:
                        extr.log.debug(
                            "Skipping quote of %s (deleted)",
                            tweet.get("rest_id"))
                        continue

            if retry:
                continue
            elif tweet:
                stop_tweets = stop_tweets_max
                last_tweet = tweet
            elif stop_tweets <= 0:
                if not count:
                    return extr._update_cursor(None)
                self.log.debug("Switching to 'count: %s'", count[-1])
                variables["count"] = count.pop()
                continue
            else:
                self.log.debug(
                    "No Tweet results (%s/%s)",
                    stop_tweets_max - stop_tweets + 1, stop_tweets_max)
                stop_tweets -= 1

            if not cursor or cursor == variables.get("cursor"):
                self.log.debug("No continuation cursor")
                return extr._update_cursor(None)

            if update_variables is None:
                variables["cursor"] = extr._update_cursor(cursor)
            else:
                variables = update_variables(variables, cursor, last_tweet)

    def _pagination_users(self, endpoint, variables, path=None):
        extr = self.extractor
        if cursor := extr._init_cursor():
            variables["cursor"] = cursor
        params = {
            "variables": None,
            "features" : self._json_dumps(self.features_pagination),
        }

        while True:
            cursor = entry = None
            params["variables"] = self._json_dumps(variables)
            data = self._call(endpoint, params)["data"]

            try:
                if path is None:
                    instructions = (data["user"]["result"]["timeline"]
                                    ["timeline"]["instructions"])
                else:
                    for key in path:
                        data = data[key]
                    instructions = data["instructions"]
            except KeyError:
                return extr._update_cursor(None)

            for instr in instructions:
                if instr["type"] == "TimelineAddEntries":
                    for entry in instr["entries"]:
                        if entry["entryId"].startswith("user-"):
                            try:
                                user = (entry["content"]["itemContent"]
                                        ["user_results"]["result"])
                            except KeyError:
                                pass
                            else:
                                if "rest_id" in user:
                                    yield user
                        elif entry["entryId"].startswith("cursor-bottom-"):
                            cursor = entry["content"]["value"]

            if not cursor or cursor.startswith(("-1|", "0|")) or not entry:
                return extr._update_cursor(None)
            variables["cursor"] = extr._update_cursor(cursor)

    def _handle_ratelimit(self, response):
        rl = self.extractor.config("ratelimit")
        if rl == "abort":
            raise self.exc.AbortExtraction("Rate limit exceeded")

        until = response.headers.get("x-rate-limit-reset")
        seconds = None if until else 60.0

        if rl and rl.__class__ is str and ":" in rl:
            rl, _, num = rl.partition(":")
            if rl == "abort":
                amt = getattr(self, "_ratelimit_amt", 1)
                num = text.parse_int(num)
                msg = f"Rate limit exceeded ({amt}/{num})"
                if amt >= num:
                    raise self.exc.AbortExtraction(msg)
                self.log.warning(msg)
                self._ratelimit_amt = amt + 1
            elif rl == "wait":
                until = None
                seconds = text.parse_float(num) or 60.0
            else:
                self.log.warning("Unsupported 'ratelimit' setting '%s'", rl)

        self.extractor.wait(until=until, seconds=seconds)

    def _process_tombstone(self, entry, tombstone):
        text = (tombstone.get("richText") or tombstone["text"])["text"]
        tweet_id = entry["entryId"].rpartition("-")[2]

        if text.startswith("Age-restricted"):
            if self._nsfw_warning:
                self._nsfw_warning = False
                self.log.warning('"%s"', text)

        self.log.debug("Skipping %s ('%s')", tweet_id, text)

    def _update_variables_search_maxid(self, variables, cursor, tweet):
        try:
            tweet_id = tweet.get("id_str") or tweet["legacy"]["id_str"]
            max_id = int(tweet_id)

            user = self.extractor._user
            if user is not None or max_id == self._var_maxid_prev:
                if user is None:
                    self.log.debug("Repeated 'max_id' value (%s)", max_id)
                # reduce 'max_id' timestamp milliseconds by 1
                # https://docs.x.com/fundamentals/x-ids
                max_id = (max_id - 0x400000) | 0x3fffff
            self.log.debug("Next 'max_id': %s", max_id)
            self._var_maxid_prev = max_id
            max_id = "max_id:" + str(max_id)

            query, n = text.re(r"\bmax_id:\d+").subn(
                max_id, variables["rawQuery"])
            if n:
                variables["rawQuery"] = query
            else:
                variables["rawQuery"] = f"{query} {max_id}"

            if prefix := getattr(self.extractor, "_cursor_prefix", None):
                self.extractor._cursor_prefix = \
                    f"{prefix.partition('_')[0]}_{tweet_id}/"
            variables["cursor"] = None
        except Exception as exc:
            self.extractor.log.debug(
                "Failed to update 'max_id' search query (%s: %s). Falling "
                "back to 'cursor' pagination", exc.__class__.__name__, exc)
            variables["cursor"] = self.extractor._update_cursor(cursor)

        return variables

    def _update_variables_search_date(self, variables, cursor, tweet):
        try:
            tweet_id = tweet.get("id_str") or tweet["legacy"]["id_str"]
            date = self.extractor._tweetid_to_datetime(int(tweet_id))

            if date == self._var_date_prev:
                variables["cursor"] = self.extractor._update_cursor(cursor)
                return variables

            dstr = f"until:{date.year:>04}-{date.month:>02}-{date.day:>02}"
            query, n = text.re(r"\buntil:\d{4}-\d{2}-\d{2}").subn(
                dstr, variables["rawQuery"])
            if n:
                variables["rawQuery"] = query
            else:
                variables["rawQuery"] = f"{query} {dstr}"

            if prefix := getattr(self.extractor, "_cursor_prefix", None):
                self.extractor._cursor_prefix = \
                    f"{prefix.partition('_')[0]}_{tweet_id}/"
            variables["cursor"] = None
            self._var_date_prev = date
        except Exception as exc:
            self.extractor.log.debug(
                "Failed to update 'until' search query (%s: %s). Falling "
                "back to 'cursor' pagination", exc.__class__.__name__, exc)
            variables["cursor"] = self.extractor._update_cursor(cursor)

        return variables
