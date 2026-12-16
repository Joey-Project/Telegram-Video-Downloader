# Custom Site Instances

gallery-dl offers generic support for a multitude of site backend software,
each internally identified by its [`basecategory`](#base-categories).

Several instances of each backend are already supported natively
(see [docs/supportedsites](supportedsites.md#2chen)),
but it is also possible to configure support for additional custom instances.

In general, this can be done in a configuration file by adding
an entry for the desired instance to the corresponding `basecategory` block.
This entry's key specifies the instance's `category`,
while its value must be an `object`
with a `root` key defining the site's root URL
and an optional `pattern` key defining a
[RegEx](https://docs.python.org/3/howto/regex.html)
pattern matching the site's domain.

If omitted, `pattern` is automatically generated from `root`.
If provided, `pattern` *must not* include a capturing group (`(...)`).
Use non-capturing groups instead (`(?:...)`).

``` json
        "<basecategory>": {
            "<custom-category-1>": {"root"   : "https://example.org"},
            "<custom-category-2>": {"root"   : "https://example.com/path",
                                    "pattern": "(?:www\\.)?example\\.com/path"}
        },
```

## URL Prefixes

Instead of individually configuring each instance,
it is also possible to download from URLs of otherwise unsupported instances
by adding a `<basecategory>:` prefix before them.

- `gelbooru_v01:https://shadowcrest.booru.org/index.php?page=post&s=view&id=60202`.
- `mastodon:https://retro.pizza/@chchchch1tf/117716982060901643`


## Options

Extractors options for custom instances
can be configured in the same way as for natively supported site's:
by specifying them in a `<custom-category>` block
in the `extractor` section next to all other sites:

``` json
        "<custom-category-1>": {
            "filename": "..."
        },
        "<custom-category-2>": {
            "directory": ["..."]
        },
```


## Base Categories

- [`Danbooru`](https://github.com/danbooru/danbooru)
- [`E621`](https://github.com/e621ng/e621ng)
- `IMHentai`
- `Nijie`
- `blogger`
- [`chevereto`](https://chevereto.com/)
- [`foolfuuka`](https://github.com/foolcode/foolfuuka)
- [`foolslide`](https://github.com/FoolCode/FoOlSlide)
- `gelbooru_v01`
- `gelbooru_v02`
- `hentaicosplays`
- `jschan`
- `kokonotsuba`
- `lolisafe`
- `lynxchan`
- `manganelo`
- [`mastodon`](https://joinmastodon.org/)
- `misskey`
- `moebooru`
- `nitter`
- `philomena`
- `postmill`
- `reactor`
- `shimmie2`
- `shopify`
- `szurubooru`
- `vichan`
- `wikimedia`
- `xenforo`


## Examples

``` json
{
    "extractor": {
        "gelbooru_v01": {
            "rozenmaidenbooru": {"root": "http://rm.booru.org"},
            "azureblade"      : {"root": "https://tab.booru.org"}
        },
        "shopify": {
            "hiutdenim": {"root": "https://hiutdenim.co.uk"},
            "ptfoods"  : {"root": "https://partakefoods.com",
                          "pattern": "(?:www\\.)?partakefoods\\.com"}
        }
    }
}
```
