# -*- coding: utf-8 -*-

# This program is free software; you can redistribute it and/or modify
# it under the terms of the GNU General Public License version 2 as
# published by the Free Software Foundation.

from gallery_dl.extractor import porngifpic


__tests__ = (
{
    "#url"     : "https://www.porngifpic.com/pin/amateur-big-67c90aef6abc7d245d454cb0",
    "#class"   : porngifpic.PorngifpicPinExtractor,
    "#results" : "https://cdn.porngifpic.com/PVmFlc7TyDXf70jMObq0Mm6KVYG3/1741228782692-q2y4v9rw5.webp",

    "date"      : "dt:2025-03-06 02:39:43",
    "extension" : "webp",
    "filename"  : "1741228782692-q2y4v9rw5",
    "height"    : 600,
    "id"        : "67c90aef6abc7d245d454cb0",
    "media_type": "gif",
    "saves"     : int,
    "title"     : "Amateur Big Tits",
    "user"      : "itsnottme",
    "user_id"   : "PVmFlc7TyDXf70jMObq0Mm6KVYG3",
    "width"     : 296,
    "tags"      : [
        "Amateur",
        "Babes",
        "Big Tits",
        "Titty Drop",
    ],
},

{
    "#url"     : "https://www.porngifpic.com/category/Big%20Tits",
    "#class"   : porngifpic.PorngifpicCategoryExtractor,
    "#pattern" : r"https://cdn\.porngifpic\.com/.+\.(?:webp|jpg)",
    "#range"   : "1-2",
    "#count"   : 2,

    "tag": "Big Tits",
},

{
    "#url"     : "https://www.porngifpic.com/search/blonde",
    "#class"   : porngifpic.PorngifpicSearchExtractor,
    "#pattern" : r"https://cdn\.porngifpic\.com/.+\.(?:webp|jpg)",
    "#range"   : "1-2",
    "#count"   : 2,

    "search": "blonde",
},

{
    "#url"     : "https://www.porngifpic.com/user-profile/P4JAUJKTl3PpyqdLN3zkWLKZz9Z2",
    "#class"   : porngifpic.PorngifpicUserExtractor,
    "#pattern" : r"https://cdn\.porngifpic\.com/.+\.(?:webp|jpg)",
    "#range"   : "1-2",
    "#count"   : 2,

    "user"   : "mazav",
    "user_id": "P4JAUJKTl3PpyqdLN3zkWLKZz9Z2",
},

{
    "#url"     : "https://www.porngifpic.com/board/cumshots-680661631838e1a1a349e695",
    "#class"   : porngifpic.PorngifpicBoardExtractor,
    "#pattern" : r"https://cdn\.porngifpic\.com/.+\.(?:webp|jpg)",
    "#range"   : "1-2",
    "#count"   : 2,

    "board"           : "cumshots",
    "board_creator"   : "mazav",
    "board_creator_id": "P4JAUJKTl3PpyqdLN3zkWLKZz9Z2",
    "board_id"        : "680661631838e1a1a349e695",
},

)
