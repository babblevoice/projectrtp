
const projectrtp = require( "../index.js" ).projectrtp
const utils = require( "./utils.js" )
const expect = require( "chai" ).expect

/*
  clienta ---> channela ---> mix ---> channelb ---> clientb (and we echo back here)
*/

module.exports = async ( mstimeout, run ) => {

  utils.log( `Create 2 channels and mix then unmix for ${mstimeout} mS` )

  const acodec = utils.randcodec()
  const bcodec = utils.randcodec()

  const clienta = await projectrtp.openchannel( {}, ( d ) => {
    if( "close" === d.action ) {
      channela.close()
      utils.logclosechannel( `Mix 2 (clienta) for ${mstimeout} mS completed with reason '${d.reason}'`, d, run )
    }
  } )
  utils.lognewchannel()

  const channela = await projectrtp.openchannel( { "remote": { "address": "127.0.0.1", "port": clienta.local.port, "codec": acodec } }, ( d ) => {
    if( "close" === d.action ) {
      utils.logclosechannel( `Mix 2 for ${mstimeout} mS completed with reason '${d.reason}'`, d, run )
    }
  } )
  clienta.remote( { "address": "127.0.0.1", "port": channela.local.port, "codec": acodec } )
  utils.lognewchannel()

  const clientb = await projectrtp.openchannel( {}, ( d ) => {
    if( "close" === d.action ) {
      channelb.close()
      utils.logclosechannel( `Mix 2 (clientb) for ${mstimeout} mS completed with reason '${d.reason}'`, d, run )
    }
  } )
  utils.lognewchannel()

  const channelb = await projectrtp.openchannel( { "remote": { "address": "127.0.0.1", "port": clientb.local.port, "codec": bcodec } }, ( d ) => {
    if( "close" === d.action ) {
      utils.logclosechannel( `Mix 2 for ${mstimeout} mS completed with reason '${d.reason}'`, d, run )
    }
  } )
  clientb.remote( { "address": "127.0.0.1", "port": channelb.local.port, "codec": bcodec } )
  utils.lognewchannel()

  expect( clientb.echo() ).to.be.true
  expect( await channela.mix( channelb ) ).to.be.true
  expect( clienta.play( { "loop": true, "files": [ { "wav": "/tmp/ukringing.wav" } ] } ) ).to.be.true

  await new Promise( ( r ) => { setTimeout( () => r(), mstimeout / 2 ) } )

  clientb.close()
  channela.unmix()
  channela.echo()

  await new Promise( ( r ) => { setTimeout( () => r(), mstimeout / 2 ) } )

  clienta.close()

}
