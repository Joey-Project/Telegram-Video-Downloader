# -*- coding: utf-8 -*-

# This program is free software; you can redistribute it and/or modify
# it under the terms of the GNU General Public License version 2 as
# published by the Free Software Foundation.

from gallery_dl.extractor import cgcosplay


__tests__ = (
{
    "#url"     : "https://cgcosplay.org/212600/",
    "#category": ("", "cgcosplay", "post"),
    "#class"   : cgcosplay.CgcosplayPostExtractor,
    "#auth"    : False,
},

{
    "#url"     : "https://cgcosplay.org/212600/",
    "#category": ("", "cgcosplay", "post"),
    "#class"   : cgcosplay.CgcosplayPostExtractor,
    "#count"   : 54,

    "post_id"    : 212600,
    "title"      : "Coser@Aumx1a",
    "description": "",
    "date"       : "dt:2025-03-08 08:07:00",
    "categories" : ["c", "social-coser", "video"],
    "tags"       : ["cosplay", "luxlo"],
},

{
    "#url"     : "https://cgcosplay.org/220474/",
    "#category": ("", "cgcosplay", "post"),
    "#class"   : cgcosplay.CgcosplayPostExtractor,
    "#auth"    : False,
},

{
    "#url"     : "https://cgcosplay.org/220474/",
    "#category": ("", "cgcosplay", "post"),
    "#class"   : cgcosplay.CgcosplayPostExtractor,
    "#count"   : 32,

    "post_id"  : 220474,
    "title"    : "Coser@amane_hina22",
},

)
