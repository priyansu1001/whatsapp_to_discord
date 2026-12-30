
https://github.com/serenity-rs/serenity
https://whatsapp-rust.jlucaso.com/quickstart
https://github.com/oxidezap/whatsapp-rust

# TODO

- securtity issues, 
- performance issues 
- call features, (will make bridge too heavy)
- memory leak? left process running after closing the process / ctrl -c the process

- gif from discord also go like this 

https://cdn.discordapp.com/attachments/1319356387666559020/1563932493655179366/f2c1a78ff8829c56b8c33bc7e2042045505802364.gif

instead of gif loading (embedding) only link is showing

- and after sending a message and editing it in discord it doesnt edit in whatsapp (cant probably)

- profile pic what the whatsapp's bridge uses to get? in discord the pic showing is different than the one showing in whatsapp (fixed)

- now cutom emoji from discord go, but custom animated emoji from discord doesnt go as gif, as you cant send .gif files as gif in whatsapp... wtf
fix -
use ffmppeg to do the conversion into a mp4 file with  gif_playback == true , (will increase ram usage)

- add ffpmeg later, instage to fix animated custom emoji and gif-video thing,

- some lottie whatsapp STICKERS ARE NOT GOING 


Old sticker was animated WebP. New sticker is WhatsApp Lottie ZIP. Discord can render animated WebP inline, not ZIP.
Evidence from Discord channel:
- Old sticker.webp: 151,876 bytes, RIFF...WEBP with VP8X, ANIM, ANMF chunks. Discord displays animated WebP inline and labels it GIF.
- New sticker.webp: 24,310 bytes, starts PK\x03\x04, ZIP entries animation/animation.json and animation/animation.json.trust_token. Discord sees archive, shows generic file.
Cause: WhatsApp reports mimetype = image/webp for Lottie stickers too. Bridge names file from MIME -> sticker.webp, uploads ZIP unchanged. StickerMessage.is_lottie = true exists in pinned waproto 0.9.0, but bridge ignores it.
Minimal fix: detect is_lottie or ZIP magic, send as sticker.was or placeholder. Real inline display needs Lottie renderer to rasterize JSON; ffmpeg alone cannot decode Lottie.

- if i upload a .gif file from my pc to the bridge/discord, it also doesnt go but shows tick, but video from my pc to bridge/discord to whatsapp goes


- 1920x1080 image goes as 1600x900 image, so discord also recieves 1600x900 image, what is this whatsapp ?

1. Ready to implement: call notifications
Plan is agreed in principle, but behavior needs your choice:
- Ping on incoming ring, missed call, or both?
- DM calls only, or group calls too?
- Proposed default: ping owner on ring only, post missed call without ping, DM calls only.

# DONE 

- location

- contacts

- how about removeing the 128x128 size retricktion, i think it interfers with normal images... maybe its ok for emoji to go diff size if want, dont do any size processing

- all emojis from discord go like this

<:Herta_Hear:1313849807684767866>,

but emojis from whatsapp come normally (probably because emoji are 


