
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

- profile pic what the whatsapp's bridge uses to get? in discord the pic showing is different than the one showing in whatsapp

- now cutom emoji from discord go, but custom animated emoji from discord doesnt go as gif, as you cant send .gif files as gif in whatsapp... wtf
fix -
use ffmppeg to do the conversion into a mp4 file with  gif_playback == true , (will increase ram usage)

- add ffpmeg later, instage to fix animated custom emoji and gif-video thing,

# DONE 

- how about removeing the 128x128 size retricktion, i think it interfers with normal images... maybe its ok for emoji to go diff size if want, dont do any size processing

- all emojis from discord go like this

<:Herta_Hear:1313849807684767866>,

but emojis from whatsapp come normally (probably because emoji are from custom discord server)

- STICKERS ARE NOT GOING

